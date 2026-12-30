# anyremote-host-core

Platform-neutral host-side adapter traits, cross-process serializable capture target descriptors, structured host errors, static refinement scheduling, and conformance tests for AnyRemote.

This crate is an internal application-layer crate (`publish = false`, `AGPL-3.0-only`). It mirrors `anyremote-client-core` so Windows, macOS, and Linux hosts share the same orchestration contracts without forcing lowest-common-denominator native APIs.
