# octoii-term

A persistent PTY holder and embeddable terminal engine for macOS and Linux. Rust 1.100 or later.

Run `cargo build --bin octoii-term-holder` to build the standalone holder. An embedding host supplies a `HolderCredentialStore` and uses `HolderLauncher` to launch or claim the holder. The holder delivers its initial credential over private pipes and starts accepting requests after the host confirms custody. Keep the holder directory private and use the OS or application credential store for the token. An unsandboxed process running as the host UID has the host's OS privileges.

Hosts can call `run_holder_main(HolderLaunchConfig)` from a dedicated entry point in their own executable and launch it with `HolderLauncher::with_entry_argument`. The holder creates its own session. If the host is managed by a Linux systemd user service, set `KillMode=process` so restarting the host preserves the holder. Compatible clients reclaim the current generation in place. The holder exits after 60 seconds with no live PTYs and no control connection by default. The next call to `connect_or_spawn_holder` starts a fresh generation if needed. `TermManager::holder_stats()` reads holder uptime, generation, control epoch and per-terminal retained output bounds.

`TermManager` creates sessions and returns `TermHandle`s. Use `attach` to get a Ground State snapshot and a filtered rendering stream. A host authorizes input, injection and termination independently. Save a `TermCheckpoint` to restore exact parser state after a host restart. The holder can replay the most recent 1 MiB of raw output per terminal. Recovery reports byte or screen gaps explicitly, and holder loss yields a separate lifecycle state.

The `process` module also exposes the local PTY launch path with a verified directory and an optional fork-time callback. A closure belongs to the process that forks and cannot be serialized over the holder socket.

## VT backends

The default feature set uses the Rust VT backend and builds without Zig. The live grid and scrollback share paged 8-byte cells, and the framer feeds printable text and control tokens directly into the selected backend. Enable `ghostty-vt` to use the `libghostty-vt` 1.0.1 backend. Apple targets use its prebuilt XCFramework. Building the feature on Linux requires Zig 0.17. `TermOptions::with_vt_backend` selects either backend explicitly in a feature build. Both backends use the same terminal query, filtering, attachment, and checkpoint contracts.

Run the shared VT differential suite and sequential performance fixtures with:

```sh
cargo test --locked --features ghostty-vt --test vt_differential
cargo test --locked --release --features ghostty-vt --test vt_performance -- --ignored --nocapture --test-threads=1
```

The performance fixtures report 100 MB output throughput, synchronized-render dirty rows, and key-to-echo p99 across 19 interactive PTYs under an independent output flood. Each busy PTY has a separate 128 KiB live-output budget inside the holder's global 8 MiB queue. Replay remains eligible for the full retained tail.

Licensed under either [Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
