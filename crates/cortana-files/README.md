# cortana-files

Create `Files` with a `FilesConfig` and an application-provided `Approver`. Register `Files::tools()` and `Files::hook()` on the agent. The crate depends only on `cortana-core` within the workspace and takes settings from its caller.

Use these tools as a last resort for work that has no dedicated tool or suitable script. `file_read` reads UTF-8 text, lists sorted directory entries, or attaches a PNG, JPEG, WebP, or GIF of up to 10 MiB for vision. `file_write` creates or overwrites one text file. `file_edit` replaces a unique match or all non-overlapping matches in one file. Both mutation tools update the real target atomically and preserve existing file permissions.

Auto mode allows ordinary reads and asks the owner before sensitive reads and mutations. Ask mode requires approval for each call. Allow mode runs every validated operation directly. Tools accept absolute paths and use the supplied home directory to expand `~`. After approval, they check that the resolved path still matches the one reviewed.

The tools record an audit event per validated call. Image bytes stay in a private cache and the hook attaches up to `max_images` recent images from the current context. Set the limit to zero to disable image storage and attachment.
