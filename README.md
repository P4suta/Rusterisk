# Rusterisk

Run phone and browser calls with an Asterisk-compatible control API.

## Installation

```sh
# Download the server archive for your platform from https://github.com/P4suta/Rusterisk/releases.
# On Linux x86-64, unpack the archive and open its directory.
tar -xzf rusterisk-0.2.0-x86_64-unknown-linux-gnu.tar.gz
cd rusterisk-0.2.0-x86_64-unknown-linux-gnu
# Set separate passwords for alice and bob in config/pjsip.conf and for api in config/ari.conf.
./bin/rusterisk --check-config --config-dir config
```

## Usage

```sh
./bin/rusterisk --config-dir config --data-dir data
# Register alice and bob on two local SIP phones at 127.0.0.1:5060 using UDP and G.711 mu-law.
# Dial 102 from alice or 101 from bob and answer on the other phone.
```

## Documentation

[Read the documentation](docs/README.md).

## License

Licensed under the [Apache License, Version 2.0](LICENSE-APACHE) or the [Massachusetts Institute of Technology (MIT) license](LICENSE-MIT), at your option.

Contributions use both licenses unless you state other terms.
