# Rusterisk CLI

Use `rusterisk-cli` to inspect calls, watch signaling, diagnose routes, and test returned audio on a running Rusterisk server.

Install a published release from crates.io with Cargo.

```sh
cargo install --locked rusterisk-cli
```

To install from a source checkout, run Cargo at the repository root.

```sh
mise x -- cargo install --locked --path crates/cli
```

Pass the server origin, username, and password source for each operation.

```sh
rusterisk-cli ping --server https://pbx.example.org --username operator --password-stdin < password.txt
rusterisk-cli reload --server https://pbx.example.org --username operator --password-stdin < password.txt
```

Supply the current password through a protected file or pipe.
Use HTTPS for remote servers.
Plain HTTP is available on loopback addresses.
A successful ping prints `pong`.
A completed reload prints `Configuration reloaded.`.

## Inspect calls and endpoints

Use a read-only Asterisk REST Interface (ARI) account for inspection.
The `status` command reports the server version and startup time.
The `endpoints` command lists configured routes and `endpoint TECH/RESOURCE` selects one route.
The `channels` command lists active call legs and `channel ID` selects one leg.
Each leg includes the identifiers of bridges that listed the channel during the inspection.
Channel and bridge reads can observe different moments during a call.

```sh
rusterisk-cli endpoint PJSIP/desk --json --server https://pbx.example.org --username reader --password-stdin < password.txt
rusterisk-cli channels --json --server https://pbx.example.org --username reader --password-stdin < password.txt
```

With `--json`, a list command returns an array.
A lookup returns a JSON object.
An empty array indicates a successful inspection with no matching resources.
Server status includes `version` and `startup_time`.
Endpoint objects include `technology`, `resource`, `routing_state`, `registration`, and `channel_ids`.
Registration is `unknown` for static and dynamic contacts because the [Asterisk endpoint model](https://github.com/asterisk/asterisk/blob/22.9.0/rest-api/api-docs/endpoints.json) reports routing availability.
Each channel object has `kind` set to `call_leg` and includes `id`, `name`, `state`, `creationtime`, and `bridge_ids`.
A failed request writes a diagnostic to standard error and exits unsuccessfully.

## Watch a call or endpoint

Use `watch channel ID` to follow one channel from its initial snapshot through hangup.
Use `watch endpoint TECH/RESOURCE` to follow changes to a route and its call legs until interrupted.
The telephone app keeps control of the call through Stasis while the observer watches.

```sh
rusterisk-cli watch channel inbound-42 --json --profile lab --password-stdin < password.txt
```

Each line of JSON contains a timestamp and a `type` of `snapshot`, `event`, or `gap`.
Channel generations distinguish calls that reuse an identifier.
A gap reports a lost connection or missed records and exits unsuccessfully.
Start another watch to get a fresh snapshot.

## Read call history and archive a recording

Run `rusterisk-cli history` for the 50 most recent calls.
Use `--limit` for up to 256 calls and pass the returned cursor to `--cursor` for the next page.
Every page uses the registrations in place at the time of the first request.
The server lists unreadable historical timestamps last and preserves their original text.

Run `rusterisk-cli doctor storage` to inspect available recording slots, failed requests, and the most recent failure reason.
Run `rusterisk-cli recordings archive NAME --output-dir DIR` with write access to move one published recording into `DIR/NAME`.
The command saves the `.wav` file and publication metadata, reads back the audio to verify its SHA-256 digest, and releases the matching server publication.
After a connection failure, repeat the command with the same directory.
If the server has replaced the recording, the saved generation protects the replacement.
Before archiving, restrict write access to the recording directory to the server and upgraded standalone writers.

## Diagnose routing and media

Use `doctor extension CONTEXT NUMBER` to follow the matched priorities and find destinations, a Stasis app, and active call legs.
Routes that depend on per-call variables can remain unresolved.
Use the CLI from the same server release for `doctor runtime`.
The command requires the server to report active call slots, slots awaiting release, the slot limit, and capacity refusals.
It also reports cumulative processing turns, late turns, and drops for call control, signaling, and media.
Use `--json` for numeric fields from the authenticated `GET /rusterisk/diagnostics/runtime` endpoint.
Use `doctor channel ID` to inspect signaling, hold, and the change in received and sent packet counts over a half-second sample.
The result includes the elapsed interval, the available observations, and a specific next check.
A server without packet statistics can still report signaling.
Verifying received audio requires a receiver that checks the signal.

```sh
rusterisk-cli doctor extension home 201 --profile lab --password-stdin < password.txt
rusterisk-cli doctor channel inbound-42 --json --profile lab --password-stdin < password.txt
```

## Verify a test call

Select a configured endpoint that answers and echoes received audio.
The command places one call with a private Stasis app and a new synthetic signal.
Use a write-capable account for the probe.

```sh
rusterisk-cli test-call PJSIP/echo --deadline 10 --json --profile lab --password-stdin < password.txt
```

The deadline accepts 1 through 120 seconds and defaults to 10 seconds.
The fields `accepted`, `answered`, and `signal_verified` identify the stage the call reached.
The command succeeds when the receiver verifies the current call's returned signal.
A busy response, no answer, silence, or a different signal produces an unsuccessful exit with the observed outcome.
The server releases the probe when the request disconnects or the deadline expires.

## Named servers

Store server origins and usernames in `rusterisk/profiles.json` under the [user configuration directory](https://specifications.freedesktop.org/basedir/latest/).
An absolute `XDG_CONFIG_HOME` selects the directory.
The default is `$HOME/.config` on Unix and `%APPDATA%` on Windows.

```json
{
  "profiles": [
    {"name": "lab", "server": "http://127.0.0.1:8088", "username": "tester"},
    {"name": "live", "server": "https://pbx.example.org", "username": "reader"}
  ]
}
```

List configured names offline with `rusterisk-cli profiles`.
Select a profile for any remote command and supply the password at invocation.

```sh
rusterisk-cli status --profile lab --password-stdin < password.txt
```

Use either a named profile or the explicit server and username options.
A missing profile, a duplicate name, an invalid origin, or an unknown configuration field causes profile selection to fail before connecting.
