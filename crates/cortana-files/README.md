# cortana-files

Create `Files` with `FilesConfig` and an application-provided `Approver`. Register `Files::tools()` for `file_read`, `file_write` and `file_edit`, and `Files::hook()` to attach recent local images. The execution settings supply the owner’s home directory, the private image cache directory and `max_images`. The crate depends only on `cortana-core` within the workspace.

The tools accept absolute paths and expand `~` using the supplied home directory. The approver receives the validated operation and the expanded and resolved paths. It can allow execution with an audit basis, deny the operation, or return an existing or new pending approval ID. The tools recheck path resolution before execution. Authorizers can require that a text snapshot still matches before a mutation runs. Writes and edits replace files atomically.

The crate records a `file` audit event with the operation, authorization basis and result statistics. The image hook attaches up to `max_images` recent images from tool results and completed approvals in the current context. Image bytes stay in the private cache. Set the limit to zero to disable image storage and attachment.

The Cortana app provides the local authorization policy, including `[files].approval`, `[files].allow` and `[files].ask`. See [Local files](../cortana/README.md#local-files) for the path rules and approval flow.
