# anyremote-client-core

Platform-neutral client orchestration, input/IME/viewport state machines, frame routing, and OS adapter traits for AnyRemote.

This crate is an internal application-layer crate (`publish = false`, `AGPL-3.0-only`). It contains no OS-specific dependencies and defines the trait boundaries implemented by platform adapters (Windows, macOS, Linux, etc.). See [`docs/cross-platform-architecture.md`](../../docs/cross-platform-architecture.md) for the full architecture design.
