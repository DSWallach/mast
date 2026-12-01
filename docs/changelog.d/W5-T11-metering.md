Model statistics now distinguish review acceptance from confirmed landing,
show recorded operation and device evidence, and separate gate reruns from
infrastructure retries. Older ledgers keep their scores and show gaps where
the new evidence was unavailable. `mast stats --format json` also reports each
run's `successor_chat_id` and `link_kind`, plus `handoff_operation_id` for
hand-offs (`unknown` when no operation was recorded). A replayed hand-off to
the same successor is recorded once, and a run that handed off more than once
shows only its newest hand-off.
