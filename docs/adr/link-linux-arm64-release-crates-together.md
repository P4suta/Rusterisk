---
date: 2026-12-05
status: proposed
---

# Link Linux ARM64 release crates together

## Context

The recording and history changes exceeded the resident memory budget of the Linux ARM64 server at idle.

## Decision

Build the Linux ARM64 distribution with [fat link-time optimization](https://doc.rust-lang.org/cargo/reference/profiles.html#lto).
Keep the [existing server and SQLite compiler settings](optimize-the-linux-arm64-server-and-sqlite-for-size.md).
Limit the ARM64 compilation container to 4 GiB and turn off swap.

## Alternatives

The workspace's thin link-time optimization exceeded the idle memory budget.
Optimizing the server crate for size exceeded the CPU limit at 64 connections.
A single Cargo job exhausted the 2 GiB container while linking the server.

## Consequences

The release linker analyzes dependencies together and needs more build time.
Revisit the setting if the package exceeds its build deadline or a runtime limit.

## Confirmation

The candidate and `v0.2.0` each ran [five trials per load](../reference-comparisons.md#compare-server-load) at 0, 2, 16, and 64 connections.
All four loads met the CPU, memory, and first-audio limits.
The ARM64 package compiled in 230 seconds with two Cargo jobs.

At 64 connections, median resident memory during calls fell from 17,072 to 16,672 KiB.
After hangup, the median fell from 17,260 to 16,860 KiB.
Median first audio arrived in 22.972 ms in one direction and 22.975 ms in the other.
