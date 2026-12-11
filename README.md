# octoii-term

A persistent PTY holder and unrestricted `libghostty-vt 1.1` terminal engine for macOS, Linux, iOS, and Windows. Rust 1.100 or later.

## Design

- **Zero opinionated filtering**: `octoii-term` is a low-level persistent PTY + VT primitive. All PTY output bytes pass through verbatim (`AttachFrame::Data`) without stripping OSCs, DCS/APC payloads, clipboard sequences, or imposing arbitrary frame limits. Embedding hosts own any protocol parsing, filtering, or security policy (such as `octoii-osc`).
- **Direct `libghostty-vt 1.1.0` C ABI**: Links the official `libghostty-vt 1.1.0` static library directly with zero third-party Rust VT wrapper crates and zero `build-dependencies`.
  - macOS & iOS: uses the official prebuilt `ghostty-vt-1.1.0.xcframework.zip` (SHA-256 verified).
  - Windows GNU: uses the official prebuilt `ghostty-vt-1.1.0-{arch}-windows-gnu.zip` (SHA-256 verified).
  - Linux / custom builds: respects `GHOSTTY_VT_LIB_DIR` or `pkg-config libghostty-vt`, falling back to building the official `libghostty-vt-1.1.0` source tarball via Zig.
- **Persistent PTY holder**: Run `cargo build --bin octoii-term-holder` or embed `run_holder_main(HolderLaunchConfig)` in your own binary via `HolderLauncher::with_entry_argument`. PTYs survive host restarts with 1 MiB raw replay tail, `TermCheckpoint` (native `libghostty-vt` snapshot), backpressure isolation, and verified directory `pre_exec` hooks.
- **Configurable query handling**: `TermOptions::auto_respond_queries` defaults to `true` (forwarding `libghostty-vt`'s `WRITE_PTY` query responses to the PTY). Set `false` and call `TermHandle::write_query_response` if your host answers queries directly.

Licensed under either [Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
