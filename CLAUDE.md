Use `cargo fmt` before committing.
Use `cargo` to list repos, generate/read docs, read src and examples, rather than searching the internet.

## Hard architecture rules

- Auth never opens the repository. `RepoAccess` must resolve everything at construction time. If an authoriser needs to inspect the object graph, that is a bug in the callback interface.
- Received pack data goes into the backend's quarantine (`StorageBackend::quarantine_pack`) and must not become live until auth has passed: no ref may point at it, fetches must not serve it (the KV backend's orphans are the one documented exception), and it becomes permanent only through `promote`. Preliminary auth runs before any pack data is read.
- Never shell out to `git` in the protocol layer or auth layer. Only `FsGitCli` is allowed to do that: after preliminary auth, against its own quarantine directory, and against the live repository only after auth passes.
- `mizzle-proto` must have no storage dependency. Do not pull storage traits or backends into it.