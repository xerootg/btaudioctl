# Packaging

| target | recipe | produced by |
|---|---|---|
| Ubuntu / Debian `.deb` | `[package.metadata.deb]` in `Cargo.toml` (`cargo deb`) | `release.yml` on every `v*` tag, attached to the GitHub release |
| Arch `.pkg.tar.zst` | `arch/PKGBUILD` (release tarball + `cargo --frozen`) | `release.yml`, attached to the release; the same PKGBUILD is what an AUR package or a private pacman repo builds |

Local builds:

```sh
cargo install cargo-deb && cargo deb            # target/debian/btaudioctl_<ver>_amd64.deb
cd packaging/arch && updpkgsums && makepkg -si  # needs the tag to exist on GitHub
```

The version is `Cargo.toml`'s; `release.yml` refuses a tag that does not
match it. After a release, commit the `sha256sums` that the workflow attached
as `PKGBUILD` and `.SRCINFO` so the checked-in recipe is reproducible.
