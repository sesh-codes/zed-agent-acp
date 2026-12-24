# zed-agent-acp

Use [Zed](https://zed.dev)'s built-in coding agent in other apps.

`zed-agent-acp` runs Zed's agent without the editor and speaks the [Agent Client Protocol](https://agentclientprotocol.com) (ACP) on stdin and stdout. Any ACP client can start it. It uses your Zed settings, your own provider keys or Zed's hosted models, and the same threads as Zed, so you can pick up a conversation you started in the editor.

> [!NOTE]
> **This is an unofficial project, not made, endorsed or supported by Zed Industries.** It's Zed's source code at a released version, unchanged, with a small program added around it. Please report problems [here](https://github.com/sesh-codes/zed-agent-acp/issues), not to Zed.

## Before you start

- **You need a model to use.** That's either a provider's API key, such as Anthropic's, or a Zed account with a plan that includes [Zed's hosted models](https://zed.dev/docs/ai/plans-and-usage). Zed Free doesn't. OpenCode's free models don't work here, as OpenCode only allows them in its own app.
- **You don't need Zed installed.** If you have it, your settings are used as they are.
- **It runs on macOS and Linux**, on Apple silicon, ARM and Intel/AMD. Linux needs glibc 2.35 or newer (Ubuntu 22.04, Debian 12). There's no Windows build.

## Install

### In Sesh

[Sesh](https://sesh.codes) is the app this was made for. In **Add an Agent…** (Sesh 0.75 or later), find **Zed Agent** and click **Get**.

### Anywhere else

Pick your platform: `darwin-aarch64` (Apple silicon), `darwin-x86_64` (Intel Mac), `linux-x86_64` or `linux-aarch64`. Then download, check and unpack the [latest release](https://github.com/sesh-codes/zed-agent-acp/releases/latest):

```sh
platform=darwin-aarch64
url=https://github.com/sesh-codes/zed-agent-acp/releases/latest/download

curl -fLO "$url/zed-agent-acp-$platform.tar.gz"
curl -fLO "$url/SHA256SUMS"
shasum -a 256 --check --ignore-missing SHA256SUMS

mkdir -p ~/.local/bin
tar -xzf "zed-agent-acp-$platform.tar.gz" -C ~/.local/bin ./zed-agent-acp
~/.local/bin/zed-agent-acp --version
```

On Linux without `shasum`, use `sha256sum` in place of `shasum -a 256`.

The Mac builds aren't notarized by Apple, so macOS blocks one downloaded with a browser. Downloading with `curl`, as above, avoids that.

## Set up your client

Add it to your [ACP client](https://agentclientprotocol.com/get-started/clients) as a custom agent: the command is the full path to `zed-agent-acp`, with no arguments.

In JetBrains IDEs, for example, choose **Add Custom Agent** from the AI Chat menu and add it to `~/.jetbrains/acp.json` ([their guide](https://www.jetbrains.com/help/ai-assistant/acp.html)):

```json
{
  "agent_servers": {
    "Zed Agent": {
      "command": "/Users/you/.local/bin/zed-agent-acp",
      "args": [],
      "env": { "ANTHROPIC_API_KEY": "your-key" }
    }
  }
}
```

Leave `env` out if your key is already saved in Zed, or if you sign in to Zed.

### Zed's hosted models

Sign in with your Zed account:

```sh
~/.local/bin/zed-agent-acp --sign-in
```

It opens Zed's sign-in page and waits for you to finish there. Clients that support signing in over ACP can offer it themselves; in Sesh, it's on the agent's page.

- **It's separate from Zed's own sign-in.** Being signed in to the editor doesn't sign you in here, and signing out here (`--sign-out`) leaves the editor signed in.
- **The sign-in is saved in your keychain.** Where there isn't one, as on many servers, it's saved in a file only you can read. Set `ZED_AGENT_ACP_NO_KEYCHAIN=1` to always use the file.
- **Your use counts toward your Zed plan**, and Zed's [terms](https://zed.dev/terms) apply. Zed hasn't approved this program, and could stop it from working.

### Provider keys

Keys come from the environment (`ANTHROPIC_API_KEY` and so on) or from where Zed saved them. See Zed's [list of providers](https://zed.dev/docs/ai/llm-providers).

On a Mac, Zed saves them in the keychain, so macOS asks before letting this program read one. Choose **Always Allow** so it doesn't ask every time. The question appears on the Mac itself; if you use that Mac remotely, set the key in the environment instead.

## What it reads and changes

It runs as you, and can read and change files and run commands like any coding agent.

| What | How it's used |
|---|---|
| **Zed's `settings.json`** | Read for your providers, [profiles](https://zed.dev/docs/ai/agent-profiles), [tool permissions](https://zed.dev/docs/ai/tool-permissions) and MCP servers. Never written |
| **Threads** | Shared with Zed, in the same `threads.db`. Threads from one show up in the other |
| **Zed's windows and layout** | Not touched. This keeps a database of its own |
| **Your Zed account** | Used only if you sign in here. Zed's own sign-in isn't read or changed |
| **Telemetry** | None is sent to Zed |

A model or profile you pick in your client applies to that session only. Permission questions don't offer **Always for …**, because Zed saves that answer in your settings.

> [!WARNING]
> **Only start it in folders you trust.** Zed asks before it trusts a new project; this doesn't. The project's `.zed/settings.json` applies right away, including any MCP servers it starts.

### Using the same thread in Zed

Zed and this program each hold an open thread in memory and save all of it, so the last one to save wins. **Continue a thread in one of them at a time.**

If Zed has added to a thread since you opened it here, your next message fails with an error instead of overwriting it. Open the thread again to pick up what's new. Zed has no such check for threads continued here.

## Troubleshooting

| Message | What to do |
|---|---|
| **Zed's agent has no model to use** | Sign in with `--sign-in`, set a provider key in the environment your client starts the agent with, or save one in Zed |
| **…your plan doesn't include Zed's hosted models** | Upgrade your Zed plan, or use a provider key |
| **Zed's settings use …, which your account doesn't have or is gone** | Your default model isn't on offer. Choose another in [Zed's agent settings](https://zed.dev/docs/ai/agent-settings) |
| **Zed's settings.json has a mistake in it** | Fix the file. Opening it in Zed shows the mistake |
| **This thread went on in Zed since it was opened here** | Open the thread again |

For more detail, set `RUST_LOG=info`. Logs go to stderr. When you [open an issue](https://github.com/sesh-codes/zed-agent-acp/issues), include the output of `zed-agent-acp --version`, and remove any keys or private code from the logs.

## For client developers

It speaks ACP version 1.

| Area | Support |
|---|---|
| **Sessions** | `session/new`, `load`, `resume`, `list` (every folder, or one `cwd`), `fork`, `prompt` and `cancel` |
| **Prompts** | Text, images and embedded context |
| **Settings** | `session/set_config_option` with `mode` (Zed's profile), `model` and `effort` |
| **Updates** | Messages, thoughts, tool calls with diffs, the plan, usage, title and slash commands |
| **Questions** | `session/request_permission`, and `elicitation/create` for forms if the client supports them |
| **MCP servers** | stdio and HTTP. The ones a client gives are added to the user's own until the program exits |

- **Sign-in:** the one method, `zed-account`, is optional. Without it or a usable key, `session/new` returns error `-32000`. Clients that send `clientCapabilities.auth.terminal` get it as a `terminal` method, to run with `--sign-in`. For others, `authenticate` opens the browser on the machine it runs on. There's also `logout` and `auth/status`.
- **Sign-in from another machine:** `--sign-in` prints a `http://127.0.0.1:PORT/` address. Forward that port under the same number, then open the address.
- **Files and commands:** it handles these itself and doesn't call the client's `fs/*` or `terminal/*` methods.
- **Subagents:** their work shows up only as the result of the tool call that started them.
- **Continuing a thread from Zed:** `session/fork` makes a copy, so the original can't be overwritten. The fork capability carries `_meta["codes.sesh/copyImports"]: true` to tell clients to prefer that. Sesh always does.
- **Exiting:** close stdin. It stops any running turns, saves and exits.

## Build from source

Install [what Zed needs](https://zed.dev/docs/development), then:

```sh
git clone https://github.com/sesh-codes/zed-agent-acp
cd zed-agent-acp
./build.sh
```

This fetches Zed's source at the version in `zed-version`, adds `bridge/` to it, and puts the program in `out/`. While working on it, `./build.sh check` is quicker.

To test a build, run the rehearsal. It plays a whole conversation against stand-ins for the model and for Zed's servers, so it needs no key or account:

```sh
cargo run --manifest-path rehearsal/Cargo.toml -- out/zed-agent-acp
```

| Path | What it is |
|---|---|
| `bridge/` | The program: ACP on one side, Zed's agent on the other |
| `rehearsal/` | The test client, stand-in model and stand-in Zed |
| `zed-version` | The Zed tag and commit it's built from |

### Moving to a newer Zed

Put the new tag and commit in `zed-version`, then build and run the rehearsal. Zed's internals change often, so expect to fix `bridge/`. A weekly job tries the newest Zed and opens an issue saying whether it still compiles.

Releases are built by [GitHub Actions](.github/workflows/build.yml) when a `v*` tag is pushed.

## License

[GPL-3.0-or-later](LICENSE), like Zed itself.
