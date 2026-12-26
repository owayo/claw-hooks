# 0001. Share the output limit between commands

Accepted on 2026-12-24.

## Context

claw-hooks puts the output of every command that reports at the same time into one message: the failed stop hooks of a run, or the extension hooks of one edit. `output_max_length` (1000 characters by default) limits that message.

The limit used to cut the joined text, keeping its head. A long output from the first command therefore hid the outputs after it. With a structural review that prints JSON and a prose linter in the same stop hook stage, the JSON used up the limit and almost none of the linter's findings reached the agent.

## Decision

`join_tool_outputs` (`src/domain/normalize.rs`) divides the limit between the outputs:

- Short outputs are kept whole. The remaining length is split equally between the longer ones, and each of those ends with `... (truncated)`.
- Every output gets at least 200 characters (`MIN_SHARED_OUTPUT_LENGTH`), which fits about one lint finding with its location and source excerpt. When there are too many outputs for that, the first ones that fit are kept and a note gives the number left out.
- The stop hook summary and the notices about commands that could not start come first, in full. The outputs share what is left.

The filters apply the limit, because only they know where one command's output ends and the next begins. The adapter still normalizes and truncates the finished message to the same limit. A test checks that this second pass changes nothing.

## Alternatives and consequences

Raising the default would only move the point where a long output hides the next one, and every message would take more of the agent's context. A separate limit per command would let the total grow with the number of hooks, so `output_max_length` would no longer bound the message.

When several outputs are long, the first one is now shorter than before. A single output is cut as before. Revisit this if agents accept separate messages from one hook call.
