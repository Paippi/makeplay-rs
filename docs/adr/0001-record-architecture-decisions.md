# 0001. Record architecture decisions

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

makeplay makes many judgement calls about how to convert video, and its sister project
[canplay](https://github.com/Paippi/canplay-rs) already records its decisions as ADRs.

## Decision

Architectural decisions are recorded in `docs/adr/`, one Markdown file per decision,
following [`template.md`](template.md), in the same way as canplay. A decision is
recorded when it affects behaviour users rely on, the structure of the code, or when it
was a real choice between alternatives. Decisions about media analysis itself belong in
canplay's records; makeplay's records reference them.

## Consequences

Each significant change comes with a short record. Records are append-only.
