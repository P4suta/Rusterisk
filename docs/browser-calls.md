# Browser calls

Run the example from the workspace root with the pinned tools.
The [local configuration](../examples/browser/config/) defines two Session Initiation Protocol (SIP) accounts and permits the page origin `http://127.0.0.1:3000`.
The supplied accounts use `test-password` for local development.

Start the Rusterisk server in one terminal.

```sh
mise x -- cargo run --locked --package rusterisk-server --bin rusterisk -- --config-dir examples/browser/config --data-dir .cache/browser-data
```

Start the page server in a second terminal.

```sh
mise x -- just browser-example
```

Open `http://127.0.0.1:3000` in two browser profiles.
Use `ws://127.0.0.1:8088/ws` as the server URL.
Connect one profile with `sip:alice@localhost`, authentication username `alice`, and password `test-password`.
Connect the other profile with `sip:bob@localhost`, username `bob`, and the same password.
Keep the optional network settings as `[]`.
Call `sip:102@localhost` from Alice and select Answer on Bob's page.
Speak from each profile and listen at the opposite receiver.
Select End call, then call `sip:101@localhost` from Bob and answer as Alice.
End call or Disconnect releases the microphone.
Press Ctrl+C in each terminal after the calls.

The browser requests microphone access when you select Call or Answer.
After a refusal, change the browser's microphone permission to permit access, then repeat the action.
Use the audio player's Play control if automatic playback needs another interaction.
[Loopback origins](https://www.w3.org/TR/secure-contexts/#is-origin-trustworthy) support local microphone access.
Remote signaling requires a `wss://` URL and the network settings supplied by the server administrator.
When a reverse proxy relays signaling to the loopback WebSocket transport, configure the transport's `external_media_address` with an address of a local network interface.
The server then binds browser media to that address instead of loopback.

`mise x -- just browser-example 3001` selects another local page port.
Update `allowed_origins` in `ari.conf` to the exact page origin and restart the server before connecting.
The example serves the maintained HTML, style sheet, and built JavaScript through the existing Rust HTTP adapter.

## Control a call through Stasis

Keep Rusterisk and the page server running to try the Asterisk REST Interface (ARI) on extension `100`.
Start the [Rust bridge example](../crates/client/examples/browser_bridge.rs) in a third terminal.

```sh
RUSTERISK_PASSWORD=test-password RUSTERISK_ENDPOINT=PJSIP/bob-endpoint mise x -- cargo run --locked --package rusterisk-client --example browser_bridge
```

Call `sip:100@localhost` from Alice and answer on Bob's page.
The bridge example receives the Stasis entry, answers Alice, calls Bob, and joins the answered channels.
Stop the bridge example with Ctrl+C when the call ends.

## Verify the browser calls

`mise x -- just browser-check` installs the lockfile, verifies the pinned signaling declarations, checks types and source rules, runs unit tests, and builds the bundle.
The isolated `just browser` campaign drives the browser through actual server requests and compares received tones and stored recording samples.
The campaign uses its own typed control fixture.
The Rust bridge example has separate HTTP and event lifecycle tests.
The campaign also checks permission recovery, cancellation, keyboard focus, targets, narrow layouts, enlarged text, and spacing.
Failure reports include bounded process and resource diagnostics.
The first call scenario measures elapsed milliseconds from just before Alice selects Call.
Its Playwright attachment records the accepted request to call Bob, both browser answers, and the observed tone at each receiver.

Use the browser image and local Asterisk image ID to run the same scenarios on both servers.
The reference run requires a Unix host with Docker Engine that supports isolated bridge mode.
Use `--dry-run` to inspect the selected images and limits.

```sh
mise x -- just interop browser --run --image "$browser_image" --reference-image "$asterisk_image"
```

Both servers passed on Linux ARM64 with Playwright `1.65.1`, Chromium `159.0.8154.6`, and the `ulaw` codec.
The direct calls to `102` and `101` delivered 660 Hz to Alice and 440 Hz to Bob on both servers.
Both browsers released microphone capture after each hangup.
The separate Stasis call to `100` delivered the same tones and preserved both signals in each stored recording.
The tests use loopback signaling and gather Asterisk media candidates on the isolated bridge.
VoiceOver, network address translation (NAT) traversal, and [Traversal Using Relays around NAT](https://www.rfc-editor.org/rfc/rfc8656.html) media relays remain unverified.

## Compare packaged servers

Pass an inspected Linux server candidate to run each server in its own container with one processor and 512 MiB of memory.
The same browser driver joins each server's isolated network namespace in turn.
Use a Docker Engine with control group version 2.
Select the candidate directory and its matching Linux target.

```sh
mise x -- just interop browser --run --image "$browser_image" \
  --reference-image "$asterisk_image" --server-target aarch64-unknown-linux-gnu \
  --server-candidate "$server_candidate"
```

Repeat the command with `--reference-first` after the candidate path to run Asterisk first.
Use the same images and candidate for both trial orders.

The resource reports record elapsed driver time and the change in the [server container's processor usage counter](https://docs.kernel.org/admin-guide/cgroup-v2.html).
The reports also capture server process resident memory before and after each driver run.
