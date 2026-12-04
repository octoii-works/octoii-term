# octoii-term

A persistent PTY holder and embeddable terminal engine for macOS and Linux. Rust 1.100 or later.

Run `cargo build --bin octoii-term-holder` to build the standalone holder. An embedding host supplies a `HolderCredentialStore` and uses `HolderLauncher` to launch or claim the holder. The holder delivers its initial credential over private pipes and starts accepting requests after the host confirms custody. Keep the holder directory private and use the OS or application credential store for the token. An unsandboxed process running as the host UID has the host's OS privileges.

Hosts can call `run_holder_main(HolderLaunchConfig)` from a dedicated entry point in their own executable and launch it with `HolderLauncher::with_entry_argument`. The holder creates its own session. If the host is managed by a Linux systemd user service, set `KillMode=process` so restarting the host preserves the holder. Compatible clients reclaim the current generation in place. The holder exits after 60 seconds with no live PTYs and no control connection by default. The next call to `connect_or_spawn_holder` starts a fresh generation if needed. `TermManager::holder_stats()` reads holder uptime, generation, control epoch and per-terminal retained output bounds.

`TermManager` creates sessions and returns `TermHandle`s. Use `attach` to get a Ground State snapshot and a filtered rendering stream. A host authorizes input, injection and termination independently. Save a `TermCheckpoint` to restore exact parser state after a host restart. The holder can replay the most recent 1 MiB of raw output per terminal. Recovery reports byte or screen gaps explicitly, and holder loss yields a separate lifecycle state.

The `process` module also exposes the local PTY launch path with a verified directory and an optional fork-time callback. A closure belongs to the process that forks and cannot be serialized over the holder socket.

Licensed under either [Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
