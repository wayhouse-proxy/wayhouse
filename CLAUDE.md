# CLAUDE.md

This repository keeps its agent and contributor guidance in [AGENTS.md](AGENTS.md)
(the [agents.md](https://agents.md) convention). Claude Code reads only `CLAUDE.md`
when both files exist, so it is imported here:

@AGENTS.md

Every session starts the same way:

1. Read [`HANDOVER.md`](HANDOVER.md): current state, locked decisions, next slice.
2. Run `make check` for a green baseline before changing anything.
