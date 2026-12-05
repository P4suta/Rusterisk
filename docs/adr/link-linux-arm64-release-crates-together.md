---
date: 2026-12-05
status: proposed
---

# Link Linux ARM64 release crates together

## Context

The Linux ARM64 server exceeded its idle memory budget after the storage changes.

## Decision

Build the Linux ARM64 distribution with [fat link-time optimization](https://doc.rust-lang.org/cargo/reference/profiles.html#lto).
Keep the [existing server and SQLite compiler settings](optimize-the-linux-arm64-server-and-sqlite-for-size.md).
Limit the ARM64 compilation container to 4 GiB and turn off swap.

## Alternatives

Thin link-time optimization exceeded the idle memory budget.
Optimizing the server crate for size exceeded the CPU limit at 64 connections.
A single Cargo job exhausted the 2 GiB container while linking the server.

## Consequences

The release linker analyzes dependencies together and needs more build time.
Revisit the setting if the package exceeds its build deadline or a runtime limit.

## Confirmation

On CPUs 0 and 1, each build ran [five trials per load](../reference-comparisons.md#compare-server-load) at 0, 2, 16, and 64 connections.
All four loads met the CPU, memory, and first-audio limits.
The ARM64 package compiled in 266 seconds with two Cargo jobs.

At 64 connections, median resident memory fell from 17,004 to 15,736 KiB during calls and from 17,188 to 15,936 KiB after hangup.
Median first audio arrived in 22.940 and 42.005 ms across the two directions.
The `v0.2.0` maxima were 44.859 and 44.862 ms.
