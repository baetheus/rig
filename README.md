# rig

This is effectively an LLM harness for me. The idea is Prompt -> Gated File
Reads and HTTP Gets -> A generated patchfile. No commands, no way to always
allow file read access, no automatic file creation, no excess chatting.

File tools can't leave the launch directory, including through symlinks. rig
works with any Chat Completions endpoint that supports tool calling.

## Install

With Nix flakes, from a checkout:

```sh
nix build                # builds ./result/bin/rig
nix run . -- --help      # builds and runs
nix profile install .    # installs rig
```

## Usage

```text
rig [OPTIONS] [PROMPT]...
```

| Option | Description |
| --- | --- |
| `-m`, `--model <NAME>` | Model to use |
| `-u`, `--base-url <URL>` | API base URL |
| `-k`, `--api-key <KEY>` | API key (visible in shell history and process listings) |
| `-c`, `--config <FILE>` | Read this [config file](#configuration) instead of `./.rig.toml` |
| `--rounds <N>`, `--read-lines <N>`, … | Change a [limit](#limits) |
| `-U`, `--unattended` | Run [without asking anything](#unattended-mode) |
| `-v`, `--verbose` | Print API [request and response](#verbose-output) headers and bodies to stderr |
| `-h`, `--help` | Show help |
| `-V`, `--version` | Show the version |

```sh
rig "Where is the config parsed?"
cat build.log | rig "why did this fail?"
rig "Summarize this project" > summary.md
```

### Verbose output

```sh
rig --verbose "Where is the config parsed?" 2> rig.log
```

`--verbose` prints every API request and response to stderr, including retries.
JSON bodies are indented, and the API key is shown as `[redacted]`. Headers that
the HTTP library adds itself, such as `Host` and `Content-Length`, are not shown.
Bodies hold the whole conversation, including file contents, so take care when
sharing a log. `get_url` requests are not printed.

### Unattended mode

```sh
rig --unattended "Fix the typos" > fix.patch
```

For scripts, `--unattended` never asks you anything. It needs a prompt, from
arguments or stdin.

- `search`, `read` and `list_tree` are allowed, still confined to the current
  directory.
- `get_url` is denied, and `ask` is not offered.
- The first patch is printed to stdout and rig exits. Nothing is applied or
  written to `.patches/`.
- Chat text that comes with tool calls goes to stderr. A final answer without a
  patch goes to stdout.
- Failed requests are not retried, and reaching the `rounds` limit is an error.

Allowed files are sent to your API provider without review, so check what the
directory holds first. It can only be turned on with the flag, not in
`.rig.toml`.

### Local and alternative providers

The API key is optional. For example, with a local Ollama server:

```sh
rig -u http://localhost:11434/v1 -m <model> "Summarize this project"
```

## Configuration

Options are set with flags or in `./.rig.toml`, read from the directory you
launch in. Flags take priority.

`--config <FILE>` reads that file instead of `./.rig.toml`; the two are not
combined. The file must exist, and what this section says about `.rig.toml`
settings applies to it too.

| Key | Description |
| --- | --- |
| `system_prompt` | Optional; replaces the built-in system prompt. Goes before the tables |
| `hidden_files` | Optional; [files to hide](#hidden-files) from the tools. Goes before the tables |
| `[gateway]` `model` | Required unless `--model` is given |
| `[gateway]` `base_url` | Required unless `--base-url` is given |
| `[gateway]` `api_key` | Optional; set it if your provider needs one |
| `[limits]` | Table of [limits](#limits) |

Empty strings count as unset. Here is every option with its default:

```toml
# system_prompt = "..."
hidden_files = [".rig.toml", ".env", ".env.*", "*.lock", "*.pem"]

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

To protect your key from untrusted projects, a `base_url` from the config file is
refused when the key comes from `--api-key`. Pass `--base-url`, or set `api_key`
in the file's `[gateway]` table.

Add `.rig.toml` to your project's `.gitignore`, since it may hold your key.

### Hidden files

`search`, `read` and `list_tree` act as if files matching `hidden_files` don't
exist, and `save` refuses to change them. Entries are file names or globs, with
`.gitignore` syntax, matched ignoring case:

| Entry | Hides |
| --- | --- |
| `.env` | Files and directories named `.env`, at any depth |
| `*.pem` | Anything ending in `.pem`, at any depth |
| `secrets/` | Directories named `secrets` and everything in them |
| `/token` or `config/token` | That path only, from the launch directory |
| `!.env.example` | Nothing; shows a file that an earlier entry hid |

As in `.gitignore`, `!` can't show a file inside a hidden directory. Symlinks
that lead to hidden files are hidden too.

`.rig.toml` and the `--config` file are always hidden, even if `hidden_files`
leaves them out or has a `!` entry for them. So are links to them.

Setting `hidden_files` **replaces** the default list, so keep the default
entries unless you mean to expose them. For example:

```toml
hidden_files = [".rig.toml", ".env", ".env.*", "*.lock", "*.pem", "secrets/"]
```

## Tools

| Tool | What it does | Permission |
| --- | --- | --- |
| `search` | Regex search, with optional context lines | once per pattern and path |
| `read` | Read a file or a range of lines | once per file |
| `save` | Propose changes as a patch to apply and/or save | you choose for each patch |
| `list_tree` | List files | once per path |
| `get_url` | Fetch an `http(s)` URL | every call |
| `ask` | Ask you a list of questions | none needed |

`search` and `list_tree` respect `.gitignore` and skip dotfiles. No file tool
sees [hidden files](#hidden-files).

## Permissions

Answer `y` to allow a call or `N` (the default) to deny it. When several calls
are waiting, `p` lets you pick one by one.

Approvals for `read`, `search` and `list_tree` last until rig exits, for the
target shown in the table. They are never written to disk.

## How edits work

The model calls `save` to create, remove, modify or rename files. rig shows you
the patch, and you choose what to do:

- `y` applies it, and rig exits.
- `s` saves it to `.patches/<date>-<hash>.patchfile` (UTC date) without touching
  your files.
- `N` (the default) rejects it, with an optional message to the model.

If an affected file has changed since the patch was made, nothing is written.

Add `.patches/` to your project's `.gitignore`.

## Security notes

- File contents and tool results you allow are sent to your API provider.
- File tools can't see [hidden files](#hidden-files), by default `.rig.toml`,
  `.env`, `.env.*`, `*.lock` and `*.pem`. **Other secret files are not
  protected** unless you add them, so take care before allowing `read` or `search`. Repeats of an allowed
  call run without asking, and see the contents as they are then.
- Check URLs before allowing `get_url`. A URL can carry data out, or point to a
  service on your local network. Redirects are reported, not followed.
- `save` refuses to write inside `.git`.
- A project's `.rig.toml` can replace the system prompt and `hidden_files`,
  which can expose `.env` and other secrets, so check it in projects you don't
  trust, especially before using `--unattended`.
- This is not an OS-level sandbox.

## Limits

The [example config](#configuration) lists every limit and its default. Values
are whole numbers from 1 to 4294967295. Each limit has a flag named after its
key, with `-` in place of `_`:

```sh
rig --rounds 80 --read-lines 1000 "Summarize this project"
```

Or set them in the `[limits]` table of `.rig.toml`. Flags win for each key, and
`rig --help` lists every flag.

## Development

With Nix flakes, `nix develop` provides the toolchain plus `build` and `run`
shortcuts (x86_64 Linux, aarch64 Linux and Apple Silicon macOS).

```sh
cargo build
cargo test
cargo clippy
cargo fmt
```


