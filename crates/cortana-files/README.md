# cortana-files

Create `Files` with a `FilesConfig` and an application-provided `Approver`. Register `Files::tools()` and `Files::hook()` on the agent. The crate depends only on `cortana-core` within the workspace and takes settings from its caller.

`file_read` pages through UTF-8 text and sorted directory entries, or views a PNG, JPEG, WebP, or GIF of up to 10 MiB. `file_write` creates or overwrites a text file. `file_edit` replaces a unique match or all non-overlapping matches. Both mutation tools update the real target atomically and preserve existing file permissions.

Auto mode allows ordinary reads and asks the owner before sensitive reads and mutations. Ask mode requires approval for each call. Allow mode runs every validated operation directly. Tools accept absolute paths and use the supplied home directory to expand `~`. After approval, they check that the resolved path still matches the one reviewed.

The tools record an audit event per validated call. Image bytes stay in a private cache and the hook attaches up to `max_images` recent images from the current context. Set the limit to zero to disable image storage and attachment.
