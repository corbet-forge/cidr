# The nixpkgs that the built-in `build = "cargo-musl"` takes zig, cargo-zigbuild and cmake from, read from `flake.lock` at
# compile time. Renovate moves the lock. A new pin changes the bytes of every program built with it.
{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  outputs = _: { };
}
