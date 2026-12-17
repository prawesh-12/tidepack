# Install Tidepack

Tidepack has builds for Linux (x86_64 and arm64) and macOS (Apple silicon). On an Intel Mac, build it with Cargo. There is no Windows build.

Pick one way. To move work between machines, install Tidepack on each of them.

| Your machine | Recommended way |
|---|---|
| Mac with Apple silicon | [Homebrew](#homebrew) |
| Linux with Homebrew | [Homebrew](#homebrew) |
| Linux without Homebrew | [Install script](#install-script-linux) |
| Intel Mac, or any machine with Rust | [Cargo](#cargo) |

## Homebrew

```sh
brew install prawesh-12/tap/tidepack-cli
```

## Install script (Linux)

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/prawesh-12/tidepack/releases/latest/download/tidepack-cli-installer.sh | sh
```

The script picks the build for your machine, installs `tidepack` into `~/.cargo/bin`, and adds that folder to your `PATH`. Open a new terminal afterwards. You can [read the script](https://github.com/prawesh-12/tidepack/releases/latest/download/tidepack-cli-installer.sh) before you run it.

## Release archive, checked by hand (Linux)

Use this to check the download yourself before you install it:

```sh
target=x86_64-unknown-linux-gnu        # on arm64: aarch64-unknown-linux-gnu
tarball=tidepack-cli-$target.tar.xz
curl -LO https://github.com/prawesh-12/tidepack/releases/latest/download/$tarball
curl -LO https://github.com/prawesh-12/tidepack/releases/latest/download/$tarball.sha256
sha256sum -c $tarball.sha256
gh attestation verify $tarball --repo prawesh-12/tidepack    # optional: needs the GitHub CLI
tar -xJf $tarball
install -Dm755 tidepack-cli-$target/tidepack "$HOME/.local/bin/tidepack"
```

If `tidepack` isn't found afterwards, add `$HOME/.local/bin` to your `PATH`.

The [release page](https://github.com/prawesh-12/tidepack/releases/latest) also has the macOS archive and a CycloneDX software bill of materials. To check the signed release manifest, read [verify the release manifest](security.md#verify-the-release-manifest).

## Cargo

```sh
cargo install tidepack-cli --locked
```

To build from a checkout of this repository, run this at its root:

```sh
cargo install --locked --path crates/tidepack-cli
```

## Check the install

```sh
tidepack --version
tidepack doctor
```

`doctor` prints one line per check, marked `ok`, `warn`, or `fail`, with a hint for each problem. Run it inside a project to also check that project's store, remotes, and agent hooks.

## Update

```sh
tidepack update            # updates through Homebrew or Cargo, whichever installed it
tidepack update --check    # says what it would run, and changes nothing
```

If you used the install script or a release archive, `update` stops with an error and says so. `tidepack update --check` tells you which case you are in. Run the script again, or download and check the new archive as shown above.

Update every machine you hand work between. Two machines with incompatible versions refuse to sync and tell you which one to upgrade.

## Next

[Set up a project](../README.md#set-up-a-project).
