# Model config file

Mast reads an optional file, `models.json`, from the engine's data directory.
It adds models or changes how existing ones appear and launch, so a new
provider model needs no rebuild. Each device has its own file, and the file
only affects the harnesses on that device.

Without the file Mast behaves as before.

## Format

A UTF-8 JSON object. `format` must be `mast.models/v1`. `harnesses` maps a
harness id (`claude-code`, `codex`, `cursor`, `opencode`, and so on, as
`list_harnesses` shows them) to a section:

```json
{
  "format": "mast.models/v1",
  "harnesses": {
    "claude-code": {
      "defaultModel": "claude-haiku-5-5",
      "models": [
        {
          "id": "claude-haiku-5-5",
          "label": "Haiku 5.5",
          "description": "Fast and cheap",
          "reasoningLevels": ["low", "medium", "high", "xhigh", "max"],
          "options": [
            {
              "id": "contextWindow",
              "label": "Context Window",
              "choices": [{ "id": "200k", "label": "200K" }, { "id": "1m", "label": "1M" }],
              "defaultChoice": "200k"
            }
          ],
          "capabilities": { "xhighNative": true, "contextWindowSuffix": false }
        }
      ]
    }
  }
}
```

Only `id` is required in a model. Fields you leave out keep the value Mast
already has for that model. A model whose id Mast does not know is added with
the label equal to its id and no reasoning levels or options until you give
them.

- `defaultModel`: the model a new chat or worker uses when none was picked.
  It applies in the process that runs the engine. The Manager worker model
  stays its own setting.
- `reasoningLevels`: values from `minimal`, `low`, `medium`, `high`, `xhigh`,
  `max`, `ultracode`, `ultrathink`, `ultra`.
- `options`: harness-specific selects such as the context window. Each needs
  at least one choice and a `defaultChoice` that is one of them.
- `capabilities.xhighNative`: the Claude CLI accepts `--effort xhigh` for this
  model. When false or absent for an unknown id, `xhigh` is sent as `max`.
- `capabilities.contextWindowSuffix`: a window above 200K is selected by
  launching `<id>[1m]`.

Provider credentials and keys never go in this file. Unknown fields make the
file invalid.

## Precedence

For one model id on one harness: this file, then Mast's built-in row, then
what the harness reports live. The layers merge field by field. The file can
override or add models; it cannot remove one. Models that the Claude CLI's own
`settings.json` names stay available.

The picker, the Manager worker settings, scheduled tasks, `list_models` and
launch validation all read the same combined list, so a model added here can be
picked, listed and launched with its exact id. Choices saved earlier keep
working.

## Reload

Mast compares the file with the last copy it read every time it builds the
catalog or starts a run. A valid change applies to the next picker open,
`list_models` call, or launch. Chats that are already running keep the model
they started with. Deleting the file returns to the built-in catalog.

If the file is not valid JSON or any entry is invalid, the whole file is
rejected and the last valid catalog stays in force (the built-ins if none was
ever valid). Mast logs each problem by path, for example
`harnesses.claude-code.models[2] (my-model): options[0].defaultChoice: "z" is
not one of the choices`, and writes the same list to `models.status.json` next
to the config file (`{"valid": false, "errors": [...]}`).
