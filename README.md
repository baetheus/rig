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
base_url = "..."
api_key = "..."   # if your provider needs one
model = "..."
EOF
rig
```

### Requirements

- A Unix-like OS
- Stable Rust
- A C compiler (for `ring`, used for TLS)

You don't need the `git` command, and your project doesn't need to be a Git repository.

## Usage

```text
rig [OPTIONS]                   Start an interactive prompt
rig chat [OPTIONS] [PROMPT]...  Answer one prompt, then exit
rig help                        Show help
```

| Option | Description |
| --- | --- |
| `-m`, `--model <NAME>` | Model to use |
| `-u`, `--base-url <URL>` | API base URL |
| `-k`, `--api-key <KEY>` | API key (visible in shell history and process listings) |
| `--no-color` | Disable colors and markdown rendering |
| `-h`, `--help` | Show help |
| `-V`, `--version` | Show the version |

### Interactive use

Enter one prompt per line. Applying a patch exits the program.

If the connection to the model times out, rig offers to retry the last request. If you decline, or the request fails in any other way, the turn is dropped from the history. The conversation is held in memory and is gone when rig exits.

| Command | Description |
| --- | --- |
| `/help` | Show help |
| `/exit` | Quit (or press Ctrl-D) |

### One-shot prompts

```sh
rig chat "Where is the config parsed?"
cat build.log | rig chat "why did this fail?"
rig chat "Summarize this project" > summary.md
```

With both arguments and piped input, the input is appended to the prompt. With neither, `chat` starts an interactive prompt.

Permission prompts go to stderr, so redirected stdout stays free of them. When stdin is a pipe, your answers are read from the terminal, never from the piped text. Without a terminal, anything not already allowed is denied.

### Local and alternative providers

The API key is optional. For example, with a local Ollama server:

```sh
rig -u http://localhost:11434/v1 -m <model>
```

## Configuration

Options are set with flags or in `./.rig.toml`, read from the directory you launch in. Flags take priority. Environment variables and `.env` files are not read.

| Key | Description |
| --- | --- |
| `model` | Required unless `--model` is given |
| `base_url` | Required unless `--base-url` is given |
| `api_key` | Optional; set it if your provider needs one |
| `no_color` | `true` disables colors and markdown rendering |

To protect your key from untrusted projects, a `base_url` from `.rig.toml` is refused when the key comes from `--api-key`. Pass `--base-url`, or set `api_key` in the file.

Add `.rig.toml` to your project's `.gitignore`, since it may hold your key.

## Tools

| Tool | What it does | Can be allowed "always" |
| --- | --- | :---: |
| `search` | Regex search, with optional context lines | yes |
| `read` | Read a file or a range of lines | yes |
| `save` | Propose edits as a patch to apply and/or save | you choose for each patch |
| `list_tree` | List files | no |
| `get_url` | Fetch an `http(s)` URL | no |
| `clarify` | Ask you a list of questions | needs no permission |

For `clarify`, rig lists every question, takes your answers one at a time, and lets you change any before submitting. They are sent along with the results of the other approved and denied calls.

`search` and `list_tree` respect `.gitignore` and skip hidden files.

## Permissions

When a tool asks, answer:

- `y` to allow it once
- `a` to always allow that tool until rig exits (where supported)
- `N` (the default) to deny it

When several calls are waiting, you can answer `y` to allow all, `p` to pick one by one, or `N` to deny all. `save` has no permission prompt; instead, you **always** choose what happens to each patch.

"Always" grants are held in memory and are never written to disk.

## How edits work

1. The model calls `save` with a subject and text replacements. Each `old` string must match exactly once. An empty `old` creates a new file.
2. rig checks that the patch applies, then shows you the model's chat text, the description and the patch. The patch starts with the subject, with diff markers escaped, and `Origin: rig:<model>`.
3. You choose what to do:
   - `a` applies it, and rig exits.
   - `s` saves it to `.patches/<date>-<hash>.patchfile` (UTC date) without touching your files.
   - `b` saves and applies it, and rig exits.
   - `r` (the default) rejects it, with an optional message to the model.

   Without a terminal, nothing is written. If anything fails, the model is told and the conversation continues.

Patches are built with [`diffy`](https://crates.io/crates/diffy) and applied in memory. Files are written only after every change in the patch has applied, and existing files keep their permissions. A patch is rejected if it no longer matches the files exactly, including line numbers, or isn't in the format `save` writes. Deleting and renaming files are not supported.

Add `.patches/` to your project's `.gitignore`.

## Security notes

- File contents and tool results you allow are sent to your API provider.
- File tools refuse `.rig.toml`, `.env` and `.env.*`. **Other secret files are not protected**, so take care before allowing `read` or `search` "always".
- Check URLs before allowing `get_url`. A URL can carry data out, or point to a service on your local network. Redirects are reported, not followed.
- `save` refuses to write inside `.git`.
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
| API timeout | 30 seconds to connect, 10 minutes without data |
| Questions per `clarify` call | 20 |

Responses are not streamed.

## Token caching

Most providers cache a repeated prompt prefix automatically. rig appends to the history and only removes a failed turn, so the prefix stays the same. For `api.openai.com` it also sends a per-project `prompt_cache_key`. Token and cache counts are shown after each response, if the provider reports them.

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
| `src/main.rs` | Arguments, configuration and the input loop |
| `src/session.rs` | API requests and tool calls |
| `src/tools.rs` | Tool definitions, path confinement and patching |
| `src/perms.rs` | Permission prompts |
| `src/ui.rs` | Terminal input and output |
