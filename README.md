# Zed's agent, outside Zed

`zed-agent-acp` runs the agent built into [Zed](https://zed.dev) as an [ACP](https://agentclientprotocol.com) agent on stdin and stdout, so other apps can start it and go on with its threads. [Sesh](https://sesh.codes) is what it was made for; any ACP client can use it.

**This isn't made, endorsed or supported by Zed Industries.** It's Zed's own source code at a released version (`zed-version`), unchanged, with a small program added around it (`bridge/`). Please report its problems here, not to Zed.

## What it uses of yours

| | |
|---|---|
| `settings.json` | Read for your providers, profiles, tool permissions and MCP servers. Never written: a model or profile picked here is for that session alone, and the permissions that would write to it (**Always for …**) aren't offered |
| Provider keys | From the environment (`ANTHROPIC_API_KEY` and so on) or where Zed keeps them. On a Mac that's the keychain, which asks you the first time, as this is another program than Zed |
| Threads | The same `threads.db` as Zed's, so threads from one show in the other |
| Zed's other database | Not touched. Zed keeps its windows and layout there, and this has its own |

**Zed's hosted models don't work here**, as it never signs in to Zed. Add a provider's own key. It sends Zed no telemetry.

OpenCode's free models don't either: OpenCode only allows them inside OpenCode, so Zed leaves them out.

On a Mac, the first session asks whether it may read a key you saved in Zed. **Always Allow** saves being asked each time.

A project's folder counts as trusted, since you started an agent in it: its `.zed/settings.json` applies, MCP servers included.

### One thread in two places

Zed and this each keep an open thread in memory and save it whole, so the last to save wins. To keep both safe:

- `session/fork` makes a copy to go on with. It's advertised with `_meta["codes.sesh/copyImports"]`, and Sesh then always continues a copy of a thread from Zed.
- A thread Zed has added to since it was opened here isn't gone on with: the prompt fails and says so.
- If you open a thread from here in Zed, go on with it in one of the two only.

## What it does over ACP

`session/new`, `load`, `resume`, `list` (all folders, or one), `fork`, `prompt` and `cancel`; permissions; forms (`elicitation/create`) for the agent's questions; the plan, usage, title and slash commands; and `session/set_config_option` for the profile, model and thinking effort. MCP servers from the client are added to yours for as long as it runs. A subagent's work shows as the result of the tool call that started it.

## Building

You need what [Zed needs](https://zed.dev/docs/development). `./build.sh` fetches Zed at `zed-version` and puts the program in `out/`. `./build.sh check` is quicker. `cargo run --manifest-path rehearsal/Cargo.toml -- out/zed-agent-acp` puts it through a conversation, with a stand-in for the model.

Released builds come from GitHub Actions (`.github/workflows/build.yml`), with a `SHA256SUMS` file.

To move to a newer Zed, put its tag and commit in `zed-version`, then build and check. Zed's internals change often, so expect to fix `bridge/`.

## License

GPL-3.0-or-later, as Zed is.
