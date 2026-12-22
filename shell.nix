# Development environment: `nix develop`, `nix-shell`, or direnv with `use flake`.
{
  pkgs ? import <nixpkgs> { },
}:

let
  # librerie che eframe/winit caricano a runtime con dlopen
  runtimeLibs = with pkgs; [
    libGL
    libxkbcommon
    wayland
    libx11
    libxcursor
    libxi
    libxrandr
  ];
in
pkgs.mkShell {
  nativeBuildInputs = with pkgs; [
    # Rust
    cargo
    rustc
    clippy
    rustfmt
    rust-analyzer
    # build
    pkg-config
    just
    fish
    # docs-site (Astro)
    nodejs_24
    # flake.nix and nix/*.nix
    nixfmt
  ];

  buildInputs =
    with pkgs;
    [
      alsa-lib
      sqlite
    ]
    ++ runtimeLibs;

  LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath runtimeLibs;
  # rust-analyzer reads the standard library sources from here
  RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
}
