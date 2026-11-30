# Headless UI driver worlds

`small` is the original fixture. `medium` is a fixed synthetic world; use it
in a scenario with `world: { preset: medium, seed: 1 }`. Scenario runs remain
report-only in the release script.

`handoff-directives` is the small world with two projects whose directive sets await
review (`world: { preset: handoff-directives, seed: 1 }`). It seeds through the engine core
with user, agent and system actors, because a user's proposal is approved at creation: rows
that read provisional (agent rows citing a user message in the chat's transcript), proposed
(agent and import rows), superseded, expired and edited, each project's approved base, and
one Needs You card per project. The engine's card loop runs under `ui-driver-hooks`; the seed also
runs a card pass for each project and confirms the card in the outline.

`scale` requires a private JSON shape. Create a SQLite backup first; the
extractor opens only the backup and emits aggregate counts. It also reads local
Git metadata to count repositories, worktrees and branches. Keep the resulting
shape outside this public repository.

Driver engine startup requires the sandbox and `MAST_DISABLE_EXTERNAL_IMPORT=1`.
The switch disables external-session import and its background repair jobs;
the sandbox also denies reads of the account's live stores.

```sh
SHAPE_DIR=$(umask 077; mktemp -d /tmp/ui-driver-shape.XXXXXX)
sqlite3 -readonly "$HOME/.mast/profiles/local/docs.sqlite3" ".backup $SHAPE_DIR/docs.sqlite3"
MAST_SHAPE_SOURCE="$SHAPE_DIR/docs.sqlite3" \
  MAST_SHAPE_OUTPUT="$SHAPE_DIR/shape.json" \
  cargo test -p mast-ui-driver --test extract_shape -- --ignored --exact extract_shape_from_backup
cp "$SHAPE_DIR/shape.json" "$SHAPE_FILE"
```

Supply the shape with `world.shape` in a scenario or with
`MAST_UI_DRIVER_SHAPE`. For example, use `world: { preset: scale, seed: 1 }`
and run `MAST_UI_DRIVER_SHAPE="$SHAPE_FILE" scripts/ui-drive run "$SCENARIO"`.
The extractor removes the backup on success and refuses output in a Git work
tree. Set both variables to private local paths first. Scale scenarios are excluded from release
runs. The driver copies the counts into its isolated scratch directory before
starting; it does not grant the sandbox access to the source file.
