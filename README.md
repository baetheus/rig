# rig

A minimal AI coding harness for Chat Completions APIs. Run it in a project directory, ask questions about the code, and review each change before it is applied.

- **You approve what it does.** Tool calls need permission, and every patch is shown in full before anything is written.
- **Writes only patches.** The only files written are patchfiles and the changes in a patch you apply.
- **Confined to your project.** File tools can't leave the launch directory, including through symlinks.
- **Works with any compatible provider.** It needs a Chat Completions endpoint with tool calling.
- **Scriptable.** Pipe input in, redirect answers out.
- **Small.** A few Rust source files, with no shell execution tool.

## Quick start

```sh
cargo install --path .
cd your/project
cat > .rig.toml <<'EOF'
[gateway]
base_url = "..."
api_key = "..."   # if your provider needs one
model = "..."
EOF
rig "Summarize this project"
```

### Requirements

- A Unix-like OS
- Stable Rust
- An x86-64 CPU with AVX2 (most since 2014), or an AArch64 CPU with the AES, SHA2 and PMULL extensions (not a Raspberry Pi 4 or older). TLS uses [`graviola`](https://crates.io/crates/graviola), which requires them
- A linker. No C code is compiled, but Rust links with the system's `cc` by default

You don't need the `git` command, and your project doesn't need to be a Git repository.

## Usage

```text
rig [OPTIONS] [PROMPT]...
```

rig answers the prompt from arguments, stdin or both, then exits. Run without arguments or piped input, it prints help. Options go before the prompt; use `--` if the prompt starts with a dash.

| Option | Description |
| --- | --- |
| `-m`, `--model <NAME>` | Model to use |
| `-u`, `--base-url <URL>` | API base URL |
| `-k`, `--api-key <KEY>` | API key (visible in shell history and process listings) |
| `--rounds <N>`, `--read-lines <N>`, … | Change a [limit](#limits) |
| `-U`, `--unattended` | Run [without asking anything](#unattended-mode) |
| `-h`, `--help` | Show help |
| `-V`, `--version` | Show the version |

### Prompts

```sh
rig "Where is the config parsed?"
cat build.log | rig "why did this fail?"
rig "Summarize this project" > summary.md
```

With both arguments and piped input, the input is appended to the prompt.

Permission prompts go to stderr, so redirected stdout stays free of them. When stdin is a pipe, your answers are read from the terminal, never from the piped text. Without a terminal, anything not already allowed is denied.

If the connection to the model times out, or the provider returns HTTP 429 or a 5xx error, rig offers to retry the request. If you decline, or the request fails in any other way, rig exits with an error. At the `rounds` limit, rig asks whether to continue for as many rounds again. The conversation is held in memory and is gone when rig exits.

### Unattended mode

```sh
rig --unattended "Fix the typos" > fix.patch
```

For scripts, `--unattended` never asks you anything. It needs a prompt, from arguments or stdin.

- `search`, `read` and `list_tree` are allowed, still confined to the current directory.
- `get_url` is denied, and `ask` is not offered.
- The first patch is printed to stdout and rig exits. Nothing is applied or written to `.patches/`.
- Chat text that comes with tool calls goes to stderr. A final answer without a patch goes to stdout.
- Failed requests are not retried, and reaching the `rounds` limit is an error.

Allowed files are sent to your API provider without review, so check what the directory holds first. It can only be turned on with the flag, not in `.rig.toml`.

### Local and alternative providers

The API key is optional. For example, with a local Ollama server:

```sh
rig -u http://localhost:11434/v1 -m <model> "Summarize this project"
```

## Configuration

Options are set with flags or in `./.rig.toml`, read from the directory you launch in. Flags take priority. Environment variables and `.env` files are not read.

| Key | Description |
| --- | --- |
| `system_prompt` | Optional; replaces the built-in system prompt. Goes before the tables |
| `[gateway]` `model` | Required unless `--model` is given |
| `[gateway]` `base_url` | Required unless `--base-url` is given |
| `[gateway]` `api_key` | Optional; set it if your provider needs one |
| `[limits]` | Table of [limits](#limits) |

Empty strings count as unset. Here is every option with its default:

```toml
system_prompt = """\
You are a coding assistant. Paths are relative to the project root. \
To change files, call save with a subject and the changes. If the user accepts and applies it, \
the program exits. \
Each round of tool calls costs the user a review, so request every call you can \
in a single response: for example, read all relevant files at once and put all \
changes in one save. Only wait when a call needs an earlier result. \
When requirements are unclear, put all your questions in one ask call."""

[gateway]
model = ""     # required
base_url = ""  # required
api_key = ""

[limits]
rounds = 40                  # tool-calling rounds before asking to continue
output_bytes = 40000         # output per search, read, list_tree or get_url
read_lines = 400             # lines per read
read_line_chars = 500        # characters per line in read
read_file_bytes = 5000000    # read refuses files of this size or larger
list_entries = 1000          # entries per list_tree
search_context_lines = 20    # lines before or after each search match
search_line_chars = 300      # characters per line in search
url_timeout_secs = 30        # get_url timeout
connect_timeout_secs = 30    # API connection timeout
response_timeout_secs = 600  # API timeout without data
questions = 20               # questions per ask call
error_chars = 500            # characters shown of an unrecognized API error
```

To protect your key from untrusted projects, a `base_url` from `.rig.toml` is refused when the key comes from `--api-key`. Pass `--base-url`, or set `api_key` in the file's `[gateway]` table.

Add `.rig.toml` to your project's `.gitignore`, since it may hold your key.

## Tools

| Tool | What it does | Permission |
| --- | --- | --- |
| `search` | Regex search, with optional context lines | once per pattern and path |
| `read` | Read a file or a range of lines | once per file |
| `save` | Propose changes as a patch to apply and/or save | you choose for each patch |
| `list_tree` | List files | once per path |
| `get_url` | Fetch an `http(s)` URL | every call |
| `ask` | Ask you a list of questions | none needed |

For `ask`, rig lists every question, takes your answers one at a time, and lets you change any before submitting. They are sent along with the results of the other approved and denied calls.

`search` and `list_tree` respect `.gitignore` and skip hidden files.

## Permissions

When a tool asks, answer:

- `y` to allow it
- `N` (the default) to deny it

For `read`, `search` and `list_tree`, a `y` lasts until rig exits, but only for the same target: the file for `read` (any line range), the path for `list_tree`, and the pattern and path for `search` (any context lines). Every `get_url` call needs its own approval, even for a URL you allowed before.

When several calls are waiting, you can answer `y` to allow all, `p` to pick one by one, or `N` to deny all. Calls that are already allowed are listed before any that need permission. `save` has no permission prompt; instead, you **always** choose what happens to each patch.

Approvals are held in memory and are never written to disk.

## How edits work

1. The model calls `save` with a subject and a list of changes, at most one per file. Each has a `type`:
   - `create`: a new file at `path` with `content`.
   - `remove`: deletes the file at `path`.
   - `modify`: changes the file at `path` with `edits` (text replacements, where each `old` string must match exactly once), moves it to `rename`, or both.
2. rig checks the changes, then shows you the model's chat text and the patch. The patch starts with the subject, with diff markers escaped, and `Origin: rig:<model>`.
3. You choose what to do:
   - `y` applies it, and rig exits.
   - `s` saves it to `.patches/<date>-<hash>.patchfile` (UTC date) without touching your files.
   - `N` (the default) rejects it, with an optional message to the model.

   Without a terminal, nothing is written. If anything fails, the model is told and the conversation continues.

Changes are prepared in memory, and patches are formatted with [`diffy`](https://crates.io/crates/diffy). Before writing anything, rig checks every file in the patch: if any has changed in any way since the patch was made, or a file now exists where one would be created or moved to, nothing is written. Modified and renamed files keep their permissions. Symlinks can't be removed or renamed.

Add `.patches/` to your project's `.gitignore`.

## Security notes

- File contents and tool results you allow are sent to your API provider.
- File tools refuse `.rig.toml`, `.env` and `.env.*`. **Other secret files are not protected**, so take care before allowing `read` or `search`. Repeats of an allowed call run without asking, and see the contents as they are then.
- Check URLs before allowing `get_url`. A URL can carry data out, or point to a service on your local network. Redirects are reported, not followed.
- `save` refuses to write inside `.git`.
- A project's `.rig.toml` can replace the system prompt, so check it in projects you don't trust.
- This is not an OS-level sandbox.

## Limits

The [example config](#configuration) lists every limit and its default. Values are whole numbers from 1 to 4294967295. Each limit has a flag named after its key, with `-` in place of `_`:

```sh
rig --rounds 80 --read-lines 1000 "Summarize this project"
```

Or set them in the `[limits]` table of `.rig.toml`. Flags win for each key, and `rig --help` lists every flag.
Responses are not streamed.

## Token caching

Most providers cache a repeated prompt prefix automatically. rig only appends to the history, so the prefix stays the same. For `api.openai.com` it also sends a per-project `prompt_cache_key`. 

Each response starts with a line on stderr showing the UTC time, the round number, the time the request took, and token and cache counts if the provider reports them. Response text is printed as written, without colors or markdown rendering.

## Development

With Nix flakes, `nix develop` provides the toolchain plus `build` and `run` shortcuts (x86_64 Linux, aarch64 Linux and Apple Silicon macOS).

```sh
cargo build
cargo test
cargo clippy
cargo fmt
```


