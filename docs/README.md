# Tidepack documentation

Tidepack is a command-line tool that snapshots a coding agent's whole workspace (files, chosen build folders and the agent's own session), restores it, forks it, and hands it off between machines over SSH or S3.

| Page | What it covers | Status |
|---|---|---|
| [Architecture](architecture.md) | How Tidepack is put together: components, data model, store layout, the write path, sync, ownership, garbage collection | Current design |
| [Security](security.md) | Threat model: what Tidepack protects, from whom, what storage can see, known limits | Current design |
| [Decisions (ADRs)](adr/README.md) | Why each important design choice was made, what else was considered, and what it costs | 28 accepted |
| [Formats](formats/README.md) | Exact byte formats, database schema, wire protocol, bucket layout | Written as each part ships |
| [Testing](testing.md) | The test suites, how to run them, the latest results, and what is still untested | Results for 0.3.0 |
| [Guides](guides/README.md) | Install, first undo, first handoff, two machines, security | Written as each feature ships |

## How these docs are kept
- **Public and accurate.** Everything here describes Tidepack as built or as decided. Planning notes and task lists aren't kept in this repository.
- **One fact, one place.** A format is specified once, in `formats/`. Other pages link to it rather than repeating it.
- **Changing an accepted decision.** Write a new ADR and mark the old one "Superseded by NNNN". See the [ADR rules](adr/README.md#rules).
- **Diagrams are Mermaid** inside the Markdown, so they render on GitHub and change in the same pull request as the text.
- **Plain language.** Short sentences; explain any term a newcomer wouldn't know.
