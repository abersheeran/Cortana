# cortana-skills

Cortana's Agent Skills extension depends on `cortana-core`. The application supplies the installation directory, the record file, a Git program, and the reviewer model to `Skills::open`.

- `Skills::hook()` adds the enabled catalog to the system prompt. `Skills::tool_source()` provides the read-only `skill` tool when the catalog is enabled. Both pick up changes to the records at the next model step.
- The app calls `install`, `list`, `enable`, and `remove` from owner commands. Installation snapshots a local or HTTPS Git source, reviews its text files with a tool-free model call, and publishes the copy with a SHA-256 digest. Findings and incomplete reviews require explicit activation.
- Each read returns bytes from the same snapshot used for digest verification. The text body is limited to 2,000 lines and 50,000 characters per call. A physical line over the character limit is clipped and paging continues at the next physical line. Binary reads report the path and size.
- The app trusts `skills.json` as owner-controlled state. The digest verifies the contents of the installed directory against that state. Scripts use the normal shell approval flow.

See the [application's Skills section](../cortana/README.md#skills) for sources, commands, and review limits.
