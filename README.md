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
| `-c`, `--config <FILE>` | Read options from this [config file](#configuration) |
| `--pager <COMMAND>` | Pager for interactive patch review |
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

In either mode, commentary accompanying tool calls goes to stderr; stdout is
reserved for the final answer or patch. A final session footer also goes to
stderr, including after ordinary runtime errors. It reports elapsed time,
steps, token totals, and separate API and tool HTTP body traffic. Applied,
saved, and printed patches include line and file change totals. Startup and
configuration errors that occur before a session starts have no footer.

Traffic totals exclude headers and transport overhead. They count serialized
request bodies submitted and response-body bytes actually read; API totals
include retries and readable error responses.

The system prompt is the same as in interactive mode, followed by a note on
these limitations. Set `unattended_prompt` in a [config file](#configuration) to
replace the note.

Allowed files are sent to your API provider without review, so check what the
directory holds first. It can only be turned on with the flag, not in a config
file.

### Local and alternative providers

The API key is optional. For example, with a local Ollama server:

```sh
rig -u http://localhost:11434/v1 -m <model> "Summarize this project"
```

## Configuration

Options are set with flags, environment variables or a config file. Flags take
priority over variables, and variables over the file.

| Variable | Same as |
| --- | --- |
| `RIG_MODEL` | `--model` |
| `RIG_BASE_URL` | `--base-url` |
| `RIG_API_KEY` | `--api-key`, without appearing in shell history or process listings |
| `RIG_PAGER` | `--pager` |

A config file is only read when you name it with `--config <FILE>`. Nothing is
loaded from the project by default. rig does not read `.env` files itself; this
repository's `nix develop` shell loads one into the environment.

| Key | Description |
| --- | --- |
| `system_prompt` | Optional; replaces the built-in system prompt. Goes before the tables |
| `unattended_prompt` | Optional; replaces the built-in note added to the system prompt in [unattended mode](#unattended-mode). Goes before the tables |
| `pager` | Optional; shell command for interactive patch review. Goes before the tables |
| `hidden_files` | Optional; more [files to hide](#hidden-files) from the tools. Goes before the tables |
| `[gateway]` `model` | Required unless set by flag or variable |
| `[gateway]` `base_url` | Required unless set by flag or variable |
| `[gateway]` `api_key` | Optional; set it if your provider needs one |
| `[limits]` | Table of [limits](#limits) |

Empty strings count as unset. Here is every option with its default:

```toml
# system_prompt = "..."
# unattended_prompt = "..."
pager = "less -FRXK --mouse"
hidden_files = []  # added to the default hidden files

[gateway]
model = ""     # required
base_url = ""  # required
api_key = ""

[limits]
rounds = 40                  # tool-calling rounds before asking to continue
output_bytes = 40000         # output per search, read, list_tree or get_url
read_lines = 400             # lines per read
read_line_chars = 500        # characters per line in read
read_file_bytes = 5000000    # read and save refuse files of this size or larger
list_entries = 1000          # entries per list_tree
search_context_lines = 20    # lines before or after each search match
search_line_chars = 300      # characters per line in search
url_timeout_secs = 30        # get_url timeout
connect_timeout_secs = 30    # API connection timeout
response_timeout_secs = 600  # API timeout without data
response_bytes = 10000000    # largest API response
questions = 20               # questions per ask call
error_chars = 500            # characters shown of an unrecognized API error
```

To protect your key from untrusted config files, a `base_url` from the file is
refused when the key comes from `--api-key` or `RIG_API_KEY`. Pass `--base-url`,
set `RIG_BASE_URL`, or set `api_key` in the file's `[gateway]` table.

A key is only sent over plain `http://` to this machine (`localhost` or a
loopback address). rig warns if a config file holding a key is accessible to
other users. Keep such files and `.env` out of version control.

### Hidden files

`search`, `read` and `list_tree` act as if hidden files don't exist, and `save`
refuses to change them. These are hidden by default:

`.rig.toml`, `.env`, `.env.*`, `.envrc`, `.git/`, `.netrc`, `.npmrc`, `.pypirc`,
`.ssh/`, `.aws/`, `*.lock`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `id_rsa*`,
`id_ed25519*`, `*.tfstate`, `*.tfvars`

The `hidden_files` entries are file names or globs, with `.gitignore` syntax,
matched ignoring case:

| Entry | Hides |
| --- | --- |
| `.env` | Files and directories named `.env`, at any depth |
| `*.pem` | Anything ending in `.pem`, at any depth |
| `secrets/` | Directories named `secrets` and everything in them |
| `/token` or `config/token` | That path only, from the launch directory |
| `!.env.example` | Nothing; shows a file that an earlier entry hid |

As in `.gitignore`, `!` can't show a file inside a hidden directory. Symlinks
that lead to hidden files are hidden too.

`.rig.toml` and the `--config` file are always hidden, even with a `!` entry for
them. So are links to them.

`hidden_files` **adds** to the default list. Use `!` entries for exceptions:

```toml
hidden_files = ["secrets/", "!Cargo.lock"]
```

Each run starts by listing the config file and the entries it added.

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

The model calls `save` to create, remove, modify or rename files. rig opens the
patch in a pager, and after you leave the pager you choose what to do:

- `y` applies it, and rig exits.
- `s` saves it to `.patches/<date>-<hash>.patchfile` (UTC date) without touching
  your files, and rig exits.
- `v` opens the patch in the pager again, then returns to this prompt.
- `N` (the default) rejects it, with an optional message to the model.

The pager defaults to `less -FRXK --mouse`. Override it with `--pager`,
`RIG_PAGER` or the config file's `pager` key, in that priority order. The command
runs through `sh -c` and receives the terminal-sanitized patch on stdin. Its
output goes to stderr, keeping stdout available for responses and redirected
patches. If the pager cannot run or exits unsuccessfully, rig prints the patch
directly instead.

Each edit replaces exact text. It must match once unless its optional `occurrence`
selects a 1-based match. Edits apply in order. No-op edits, unchanged
modifications, and empty change lists are allowed. Invalid edits are reported
together with suggested corrections, and a rejected save writes nothing.

If an affected file has changed since the patch was made, nothing is written.

Add `.patches/` to your project's `.gitignore`.

## Security notes

- File contents and tool results you allow are sent to your API provider.
- File tools can't see [hidden files](#hidden-files). **Other secret files are
  not protected** unless you add them, so take care before allowing `read` or
  `search`. Repeats of an allowed call run without asking, and see the contents
  as they are then.
- Check URLs before allowing `get_url`. A URL can carry data out, or point to a
  service on your local network. Loopback, private and link-local addresses are
  marked in the prompt, but names are not looked up, so a public-looking name can
  still lead to one. Redirects are reported, not followed.
- API redirects are not followed either.
- `save` refuses to write inside `.git`.
- A config file can replace the system and unattended prompts, show hidden files
  with `!` entries, raise limits and set the pager command that rig runs through
  `sh -c`, so check one you didn't write before passing it to `--config`.
- This is not an OS-level sandbox.

## Limits

The [example config](#configuration) lists every limit and its default. Values
are whole numbers from 1 to 4294967295. Each limit has a flag named after its
key, with `-` in place of `_`:

```sh
rig --rounds 80 --read-lines 1000 "Summarize this project"
```

Or set them in the `[limits]` table of a config file. Flags win for each key, and
`rig --help` lists every flag.

## Development

rig is Unix only. With Nix flakes, `nix develop` provides the toolchain and loads
`.env` if there is one (x86_64 Linux, aarch64 Linux and Apple Silicon macOS).
`nix flake check` runs the tests, clippy, the format check and `cargo audit`.

```sh
cargo build
cargo test
cargo clippy
cargo fmt
```

### Code map

| File | Contents |
| --- | --- |
| `src/main.rs` | Startup, the prompt and non-stable content hashing |
| `src/config/` | Flags, variables, the config file, limits and help (`help.rs`) |
| `src/session.rs` | The conversation and tool call handling |
| `src/api.rs` | API requests and retries |
| `src/perms.rs` | Which calls are allowed |
| `src/tools/mod.rs` | The tool registry and tools |
| `src/tools/save.rs` | Planning, rendering, applying and saving patches |
| `src/paths.rs` | Path confinement and hidden files: the security boundary |
| `src/net.rs` | Shared HTTP agents, bounded reads and URL checks |
| `src/ui.rs` | Output and prompts |

The flow is `main` → `config::load` → `Session::send` → `Api::request` and
`Session::answer` → `perms` → `Parsed::run`.

### Adding a tool

1. In `src/tools/`, write an arguments struct with `deny_unknown_fields`, a schema
   function and its methods.
2. Add a `Call` variant and dispatch entries, then an entry to `TOOLS`. Permissions
   and help follow from the registry.
3. Add a row to the [tools table](#tools); a test checks for it.


