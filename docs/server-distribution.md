# Server candidate packages

Each candidate contains the `rusterisk` server, the `rusterisk-cli` client, configuration examples, and both license texts.
Unix candidates use `tar.gz` and Windows candidates use `zip`.
Unpack a candidate into an empty directory and run commands from its root.

## Make the first call

Choose a password for the `api` account in `config/ari.conf`.
Choose a separate password for each phone account in `config/pjsip.conf`.
The sample HTTP and Session Initiation Protocol (SIP) listeners bind to loopback.
Run both phones on the same computer as the server.

On Linux and macOS, check both versions and validate the configuration before starting the server.

```sh
./bin/rusterisk --version
./bin/rusterisk-cli --version
./bin/rusterisk --check-config --config-dir config
./bin/rusterisk --config-dir config --data-dir data
```

On Windows, use the executable with the `.exe` extension.

```powershell
.\bin\rusterisk.exe --version
.\bin\rusterisk-cli.exe --version
.\bin\rusterisk.exe --check-config --config-dir config
.\bin\rusterisk.exe --config-dir config --data-dir data
```

Register two softphones using SIP over User Datagram Protocol (UDP) at `127.0.0.1:5060`.
Use `alice` and `bob` as their respective SIP usernames and authentication IDs.
Enter the matching passwords from `config/pjsip.conf` and enable G.711 μ-law on both phones.
Dial `102` on Alice's phone, answer on Bob's phone, and speak in each direction.
Hang up and dial `101` from Bob's phone to reach Alice.
Extension `100` enters the Stasis app `calls`.

For local diagnostics, save the Asterisk REST Interface (ARI) password for `api` in a file readable only by your account.
Open another terminal to check the destination and its registration before dialing.

```sh
./bin/rusterisk-cli doctor extension internal 102 --server http://127.0.0.1:8088 --username api --password-stdin < ari-password.txt
```

For an answered call with no sound, list the active channels and substitute the affected channel identifier for `CHANNEL_ID`.
The runtime diagnosis reports the occupied slots, slots awaiting media release, configured limit, and capacity refusals.

```sh
./bin/rusterisk-cli channels --server http://127.0.0.1:8088 --username api --password-stdin < ari-password.txt
./bin/rusterisk-cli doctor channel CHANNEL_ID --server http://127.0.0.1:8088 --username api --password-stdin < ari-password.txt
./bin/rusterisk-cli doctor runtime --server http://127.0.0.1:8088 --username api --password-stdin < ari-password.txt
```

In PowerShell, pipe the password file to the packaged client.

```powershell
Get-Content -Raw .\ari-password.txt | .\bin\rusterisk-cli.exe doctor extension internal 102 --server http://127.0.0.1:8088 --username api --password-stdin
```

## Try an incoming test line

Work in a private copy of the sample configuration.
Add the two test line fragments once to the copy.

```sh
cp -R config trial-config
cat config/test-line-pjsip.conf >> trial-config/pjsip.conf
cat config/test-line-extensions.conf >> trial-config/extensions.conf
```

Set separate passwords for `alice`, `bob`, `charlie`, and `gateway` in `trial-config/pjsip.conf`.
Choose the management password in `trial-config/ari.conf`.
Use SIP over UDP and G.711 μ-law for all four accounts.
Register the phones as `alice`, `bob`, and `charlie` to receive calls at `101`, `102`, and `103`, respectively.
Configure a local test gateway at `127.0.0.1:5070` to authenticate to Rusterisk as `gateway`.
Extension `901` sends the number `5551200` to the gateway.
The sample uses loopback for the gateway, phones, and listeners.

Validate the trial settings and inspect the dialed numbers before starting Rusterisk.
Stop the first-call server before starting a trial server on the same ports.

```sh
./bin/rusterisk --check-config --explain --config-dir trial-config
./bin/rusterisk --config-dir trial-config --data-dir trial-data
```

The offline report follows fixed destinations, shows where control continues after `Dial` or `Stasis` returns, and marks routes selected during a call.
For unsupported operations such as `AGI`, the report identifies the migration location and the command returns a failing exit status.
Port availability, live registration, and received audio require a running server.

Call `5550101` from the gateway.
Alice and Bob ring together for up to 15 seconds.
Answer on either phone and listen in both directions.
Hang up and call again without answering either phone to reach Charlie.
Call `5550100` to enter the Stasis app `reception`.
An unavailable app sends the caller to the same ring group.

## Diagnose a missed call and restore the route

Keep a copy of the working dialplan before changing one number.

```sh
cp trial-config/extensions.conf trial-extensions.backup
```

After the phones register, run the live diagnosis for the incoming number.

```sh
./bin/rusterisk-cli doctor extension from-line 5550101 --server http://127.0.0.1:8088 --username api --password-stdin < ari-password.txt
```

Check the context and the dialed digits if the diagnosis has no matching route.
If the route names the expected phone but its registration is absent, check its SIP server, authentication username, and password, then register it again.
If the phone answers but speech is missing, inspect both channels with `doctor channel` and repeat the two-way audio test.

To rehearse a cutover, keep an answered call to `5550101` open.
In `trial-config/extensions.conf`, change only the first `Dial` for `5550101` to `Dial(PJSIP/charlie,15)`.
Check the configuration before asking the running server to reload it.

```sh
./bin/rusterisk --check-config --explain --config-dir trial-config
./bin/rusterisk-cli reload --server http://127.0.0.1:8088 --username api --password-stdin < ari-password.txt
```

Place a second gateway call to `5550101` and answer as Charlie.
Hang up the second call and keep the first call connected.
To rehearse a missed call, unregister Charlie and call `5550101` again from the gateway.
Use the live diagnosis to identify the unavailable destination.
Restore the saved dialplan, validate it, and reload the running server.

```sh
cp trial-extensions.backup trial-config/extensions.conf
./bin/rusterisk --check-config --explain --config-dir trial-config
./bin/rusterisk-cli reload --server http://127.0.0.1:8088 --username api --password-stdin < ari-password.txt
```

Repeat the live diagnosis and call the number again to reach Alice or Bob.
Speak in both directions on the original call before hanging up.
Before distribution, ask an administrator using Rusterisk for the first time to diagnose the missed call, restore the saved route, and verify speech on the original and new calls.
For a carrier trial, direct only the selected number or line to the tested route and keep its previous destination for rollback.

## Upgrade or restore a backup

Stop the server and all standalone recording writers that share the data directory.
Back up the entire `config` directory and the entire directory selected by `--data-dir`.
Keep the SQLite database, recording files, and pending recording stages together.
Unpack the new package into a fresh directory.
Copy the backed-up configuration and data into the directory.
Grant write access to the new data directory only to accounts running upgraded software.
If legacy writers must stay in service, run them under separate accounts and give them separate data directories.
Validate the copied configuration with `--check-config`.
Start the new server with the copied data.
Startup recovers active calls and unfinished recording operations before serving requests.
The first upgrade imports legacy recording stages.
Upgrade every standalone writer before letting it open the migrated directory.
Older writers can leave unfinished recordings outside the recovery journal.
They can also replace published audio without changing its archive generation.
After startup, the server compares published recordings with the catalog in small batches.
To restore a backup, stop the server and all writers, then start the matching server and writers with a fresh copy of both backed-up directories.

## Verify a candidate

Candidate verification checks archive contents and executable headers before native startup and API tests.
Header checks establish the declared format and processor.
The checks follow the [Executable and Linkable Format header](https://gabi.xinuos.com/elf/02-eheader.html), [Mach-O header](https://github.com/apple-oss-distributions/xnu/blob/main/EXTERNAL_HEADERS/mach-o/loader.h), and [Portable Executable header](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format) definitions.
Native execution and dependency checks establish runtime compatibility for the selected candidate.

Build and inspect a candidate with the maintained distribution commands.

```sh
mise x -- just distribution-server-build aarch64-apple-darwin
mise x -- just distribution-server-check-content <candidate-directory> aarch64-apple-darwin
mise x -- just distribution-server-check-startup <candidate-directory>
```

The startup check selects the host operating system and processor.
It checks version output and the packaged configuration before starting an extracted executable.
On Linux and macOS, it also checks system library resolution before startup.
On Windows, it checks loaded dynamic-link library paths while the extracted executable runs.
A separate configuration copy changes only the sample HTTP and SIP listener ports.
The runner retains bounded command logs under `.cache/distributions/server-startup`.
It requires a complete readiness record, graceful shutdown, and both listener ports to become available.
It removes the owned extraction and runtime data after the check.
The software development kit (SDK) check connects an independent client to the packaged server.
Use `--consumer-jobs` to control the Cargo jobs for client preparation.
The default is two jobs.
The release gate uses one Cargo job for the SDK consumer on Windows.

```sh
mise x -- cargo run --locked --target-dir target/xtask --package xtask -- distribution server verify --candidate "$server_candidate" --sdk-candidate "$sdk_candidate" --consumer-jobs 1
```

To exercise a native archive with two phones, set `RUSTERISK_PACKAGED_ROOT` to its extracted directory.
To check an upgrade and restore a stopped backup, set `RUSTERISK_BASELINE_SERVER` to the previous release executable and `RUSTERISK_CANDIDATE_SERVER` to the extracted candidate executable.
The upgrade test accepts a baseline with schema version 2 or 3.
The checks create temporary settings and data directories and use loopback ports.

```sh
cargo test --locked -p rusterisk-server --test sip_call the_packaged_phones -- --ignored
cargo test --locked -p rusterisk-server --test process_recovery the_candidate_upgrades -- --ignored
```

On Apple silicon, request [Rosetta execution](https://developer.apple.com/documentation/apple-silicon/building-a-universal-macos-binary) explicitly when checking a macOS Intel candidate.

```sh
mise x -- just distribution-server-build x86_64-apple-darwin
mise x -- just distribution-server-check-content <candidate-directory> x86_64-apple-darwin
mise x -- just distribution-server-check-startup-rosetta <candidate-directory>
```

The runner reports `execution=rosetta` and rejects unsupported host combinations.
Translated startup doesn't establish native Intel performance.
Use `distribution-server-check-startup-target <candidate-directory> <target>` to select another native target explicitly.

The native plan and build commands accept a Cargo job count and a build timeout in seconds.
The defaults are two Cargo jobs and a 900-second build timeout.
The following commands use one Cargo job and a build timeout of 1,800 seconds.

```powershell
mise x -- just distribution-server-plan x86_64-pc-windows-msvc 1 1800
mise x -- just distribution-server-build x86_64-pc-windows-msvc 1 1800
```
