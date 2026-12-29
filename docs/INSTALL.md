# Installing muzzle

Prebuilt binaries are published for macOS (Apple silicon) and Linux (`x86_64`, `aarch64`).

## Homebrew (macOS and Linux)

```sh
brew install martintrojer/tap/muzzle
```

## Debian 12+ and Ubuntu 22.04+ (APT)

```sh
curl -fsSL https://martintrojer.github.io/apt/martintrojer.gpg | sudo tee /usr/share/keyrings/martintrojer.gpg >/dev/null
cat <<'EOF' | sudo tee /etc/apt/sources.list.d/martintrojer.sources >/dev/null
Types: deb
URIs: https://martintrojer.github.io/apt
Suites: stable
Components: main
Signed-By: /usr/share/keyrings/martintrojer.gpg
EOF
sudo apt update && sudo apt install muzzle
```

Individual `.deb` packages are also attached to each [GitHub release](https://github.com/mu-crew/muzzle/releases).

## Fedora and EPEL 9/10 (Copr)

```sh
sudo dnf copr enable martintrojer/muzzle
sudo dnf install muzzle
```

EPEL 9 uses the static musl build automatically (glibc 2.34); Fedora and EPEL 10 use the glibc build.

## Arch Linux (Pacman)

Signed binary packages (`x86_64` and `aarch64`), compatible with `pacman`, `paru`, and `yay`:

```sh
curl -fsSL https://martintrojer.github.io/arch/martintrojer.asc | sudo pacman-key --add -
sudo pacman-key --lsign-key 93E2ECB818B105C553936FE2D588210C663CD427
cat <<'EOF' | sudo tee -a /etc/pacman.conf >/dev/null

[martintrojer]
Server = https://martintrojer.github.io/arch/$arch
EOF
sudo pacman -Syu muzzle
```

## npm / mise

```sh
npm i -g @mu-crew/muzzle
# or:
mise use -g github:mu-crew/muzzle
```

For the pi extension and skill:

```sh
pi install npm:@mu-crew/muzzle
```

## Nix (Linux and macOS)

```sh
nix profile install github:mu-crew/muzzle
```

`flake.nix` also provides `overlays.default`.

## Cargo (from source)

Requires Rust 1.89+:

```sh
cargo install --locked muzzle-cli
```

## Release tarballs

Prebuilt `.tar.gz` archives (`gnu`, static `musl`, and `aarch64-apple-darwin`) with `SHA256SUMS` are on the [releases page](https://github.com/mu-crew/muzzle/releases).

## Post-install setup

```sh
muzzle init
muzzle doctor
```
