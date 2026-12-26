# harness

A minimal AI coding harness for OpenAI-compatible APIs. Run it in a project directory, ask questions about the code, and review each change before it is applied.

- **You approve what it does.** Tool calls need permission, and every patch is shown in full before it is applied.
- **Confined to your project.** File tools can't leave the launch directory, including through symlinks.
- **Works with any compatible provider.** It needs a Chat Completions endpoint with tool calling.
- **Scriptable.** Pipe input in, redirect answers out.
- **Small.** A few Rust source files, with no shell execution tool.

## Quick start

```sh
cargo install --path .
cd your/project
export OPENAI_API_KEY=...
export OPENAI_MODEL=...
harness
```

### Requirements

- A Unix-like OS
- Stable Rust
- A C compiler (for `ring`, used for TLS)

You don't need the `git` command, and your project doesn't need to be a Git repository.

## Usage

```text
harness [OPTIONS]                   Start an interactive session
harness chat [OPTIONS] [PROMPT]...  Answer one prompt, then exit
harness help                        Show help
```

| Option | Description |
| --- | --- |
| `-m`, `--model <NAME>` | Model to use (overrides `OPENAI_MODEL`) |
| `-u`, `--base-url <URL>` | API base URL (overrides `OPENAI_BASE_URL`) |
| `-h`, `--help` | Show help |
| `-V`, `--version` | Show the version |

### Interactive sessions

Enter one prompt per line. The conversation is kept until you exit and is not saved. If a request fails, that turn is dropped from the history and you can try again. Files changed during the turn stay changed.

| Command | Description |
| --- | --- |
| `/help` | Show help |
| `/exit` | Quit (or press Ctrl-D) |

### One-shot prompts

```sh
harness chat "Where is the config parsed?"
cat build.log | harness chat "why did this fail?"
harness chat "Summarize this project" > summary.md
```

With both arguments and piped input, the input is appended to the prompt. With neither, `chat` starts an interactive session.

Permission prompts go to stderr, so redirected stdout stays free of them. When stdin is a pipe, your answers are read from the terminal, never from the piped text. Without a terminal, anything not already allowed is denied.

### Local and alternative providers

The API key is optional when you set a base URL. For example, with a local Ollama server:

```sh
harness -u http://localhost:11434/v1 -m <model>
```

## Configuration

| Variable | Description |
| --- | --- |
| `OPENAI_MODEL` | Required unless `--model` is given |
| `OPENAI_API_KEY` | Required for the default API, otherwise optional |
| `OPENAI_BASE_URL` | Default: `https://api.openai.com/v1` |
| `HOME` | Required. Saved permissions live beneath it |
| `NO_COLOR` | Disables colors and markdown rendering |

### `.env` files

`OPENAI_*` variables are also read from `./.env`. Flags take priority, then the shell, then `.env`.

```sh
OPENAI_API_KEY="..."
export OPENAI_MODEL=...   # `export` and comments are allowed
```

`${VAR}` references are not expanded. To protect your key from untrusted projects, a base URL from `.env` is refused when the key comes from your shell. Pass `--base-url`, or set the key and URL in the same place.

## Tools

| Tool | What it does | Can be allowed "always" |
| --- | --- | :---: |
| `search` | Regex search, with optional context lines | yes |
| `read` | Read a file or a range of lines | yes |
| `check_patch` | Validate edits and save them as a patchfile | yes |
| `list_tree` | List files | no |
| `get_url` | Fetch an `http(s)` URL | no |
| `offer_patch` | Show a patch, then offer to apply it | no |

`search` and `list_tree` respect `.gitignore` and skip hidden files.

## Permissions

When a tool asks, answer:

- `y` to allow it once
- `a` to always allow that tool in this project (where supported)
- `N` (the default) to deny it

When several calls are waiting, you can answer `y` to allow all, `p` to pick one by one, or `N` to deny all. Applying a patch is **always** confirmed separately.

"Always" grants are stored in `~/.config/harness/perms.json`, outside the project, so a repository can't pre-approve itself. To revoke a grant, edit or delete that file.

## How edits work

1. The model calls `check_patch` with text replacements. Each `old` string must match exactly once. An empty `old` creates a new file.
2. The harness checks that the patch applies and saves it to `.harness/<id>.patch`. Your source files are not yet touched.
3. The model calls `offer_patch`. You see the diff and answer `y` or `N`.

Patches are built with [`diffy`](https://crates.io/crates/diffy) and applied in memory. Files are written only after every change in the patch has applied, and existing files keep their permissions. A patch is rejected if it no longer matches the files exactly, including line numbers, or isn't in the format `check_patch` writes. Deleting and renaming files are not supported.

Add `.harness/` to your project's `.gitignore`.

## Security notes

- File contents and tool results you allow are sent to your API provider.
- File tools refuse `.env` and `.env.*`. **Other secret files are not protected**, so take care before allowing `read` or `search` "always".
- Check URLs before allowing `get_url`. A URL can carry data out, or point to a service on your local network. Redirects are reported, not followed.
- This is not an OS-level sandbox.

## Limits

| Limit | Value |
| --- | --- |
| Tool-calling rounds per prompt | 40 |
| Output per `search`, `read`, `list_tree` or `get_url` call | about 40 KB |
| Lines per `read` | 400 (500 characters each) |
| File size for `read` | under 5 MB |
| Entries per `list_tree` | 1,000 |
| `get_url` timeout | 30 seconds |

Responses are not streamed.

## Development

```sh
cargo build
cargo test
cargo clippy
cargo fmt
```

With Nix flakes, `nix develop` provides the toolchain plus `build` and `run` shortcuts (x86_64 Linux, aarch64 Linux and Apple Silicon macOS).

| File | Contents |
| --- | --- |
| `src/main.rs` | Arguments, configuration and the conversation loop |
| `src/tools.rs` | Tool definitions, path confinement and patching |
| `src/perms.rs` | Permission prompts and saved grants |
| `src/ui.rs` | Terminal output and error messages |
