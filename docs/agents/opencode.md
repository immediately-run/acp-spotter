# opencode under Spotter

Checked by [SPT-19](../../tickets/SPT-19.md): `crates/acp-spotter/tests/opencode.rs` runs
`opencode acp` (version **1.19.6**, the test's `OPENCODE_VERSION`) through `acp-spotter launch`,
with a model stub on loopback. Set `OPENCODE_BIN` to the binary to run it; without it, the test
says it is skipped. Fieldhouse runs opencode legs under Spotter first (its FLDH-82).

What the test covers end to end:

- the launch's first prompt, printed by `launch` with exit status 0;
- a person joining with a steer join and answering opencode's permission request (`bash` set to
  `ask`), recorded as `perm.resolved` with the person;
- a literal split across two chunks, masked in what `launch` prints, in what a client receives,
  and in the journal;
- a second prompt from the person, cancelled while the model stalls, settling `cancelled`;
- `drain`, and every record's `t` and `from`: opencode's stdout as `acp.out`, its logs
  (`--print-logs`) as `agent.stderr`.

## Where opencode's ACP meets a Spotter rule

| What opencode does | The rule it meets | What happens |
|---|---|---|
| Every `agent_message_chunk` carries a `messageId`. | R-SPT-14, streams | **Fixed here.** Before this, a chunk with any key beside its text was masked on its own, so a secret split across two of opencode's chunks left unmasked (the test caught it). A chunk may now carry its `messageId`; held text leaves under its own message's id. |
| `initialize` offers `authMethods` (`opencode-login`), `loadSession`, and `sessionCapabilities` `close`, `fork`, `list`, `resume`. | R-SPT-13, R-SPT-32 | Clients see them in the cached `initialize`; `session/load` and `session/resume` are refused `-33004`, and the rest are not in the table. Advertising only what a client may call is SPT-13's. |
| `session/new` answers with `configOptions`: a model selector listing every provider opencode knows. | R-SPT-32 | Clients see the list; changing a config option is not in the table, so is refused. Whether a person should switch a leg's model is the embedding's question. |
| `available_commands_update` lists commands and skills opencode found, including the user's (`~/.claude/skills`). | R-SPT-14; §11 | Masked like any text and shown to clients. The embedding gives opencode a home of its own, so nothing of another user's reaches a session; the test does the same. |
| Each prompt also sends a title request to the model (`small_model`). | none | A gateway or budget sees two requests per prompt. |
| Its default model is `opencode/big-pickle`, which needs the network. | none | The embedding names the model (`model`, `small_model`) in `opencode.json`. |
| A provider package (`@ai-sdk/openai-compatible`) is fetched from npm on first use. | none | The embedding's template fetches it once into opencode's cache; nothing in the session needs the registry. |
| Logs go to a file in its data directory, or to stderr with `--print-logs`. | R-SPT-17 | With `--print-logs` they are journalled as `agent.stderr`, masked, within the stderr budget. |
| The prompt's result carries `"_meta": {}`. | R-SPT-12 | Forwarded; only `_meta.spotter` is stripped. |

No difference found breaks a session.
