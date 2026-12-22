# The music-cat package: the window, the daemon and the command line program.
# Built by flake.nix; also usable with callPackage.
{
  lib,
  rustPlatform,
  pkg-config,
  alsa-lib,
  sqlite,
  libGL,
  libxkbcommon,
  wayland,
  libx11,
  libxcursor,
  libxi,
  libxrandr,
  commit ? "",
  sourceDate ? null,
}:

let
  cargo = lib.importTOML ../Cargo.toml;
  # eframe and winit load these with dlopen, so the linker never records them.
  windowLibs = [
    libGL
    libxkbcommon
    wayland
    libx11
    libxcursor
    libxi
    libxrandr
  ];
in
rustPlatform.buildRustPackage {
  pname = "music-cat";
  inherit (cargo.workspace.package) version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../crates
      ../deploy
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [ pkg-config ];
  buildInputs = [
    alsa-lib
    sqlite
  ];

  cargoBuildFlags = [
    "-p"
    "mcatd"
    "-p"
    "mcat"
    "-p"
    "mcat-gui"
  ];
  cargoTestFlags = [ "--workspace" ];
  checkFlags = [
    # Sets the setuid and setgid bits, which the Nix build sandbox refuses.
    "--skip=retag::tests::retag_preserves_unix_file_metadata"
  ];

  env = {
    MCAT_COMMIT = commit;
  }
  // lib.optionalAttrs (sourceDate != null) { SOURCE_DATE_EPOCH = toString sourceDate; };

  postInstall = ''
    install -Dm644 deploy/mcat-gui.desktop $out/share/applications/mcat-gui.desktop
    substituteInPlace $out/share/applications/mcat-gui.desktop \
      --replace-fail "Exec=mcat-gui" "Exec=$out/bin/mcat-gui"
    install -Dm644 crates/mcat-gui/icons/128x128@2x.png \
      $out/share/icons/hicolor/256x256/apps/mcat-gui.png
    install -Dm644 crates/mcat-gui/icons/icon.svg \
      $out/share/icons/hicolor/scalable/apps/mcat-gui.svg
    install -Dm644 deploy/mcatd.service $out/lib/systemd/user/mcatd.service
    substituteInPlace $out/lib/systemd/user/mcatd.service \
      --replace-fail "ExecStart=%h/.local/bin/mcatd" "ExecStart=$out/bin/mcatd"
    install -Dm644 deploy/config.toml.example $out/share/doc/music-cat/config.toml.example
  '';

  # After the fixup phase, which would drop these entries as unused.
  postFixup = ''
    patchelf --add-rpath ${lib.makeLibraryPath windowLibs} $out/bin/mcat-gui
  '';

  meta = {
    description = "A music player for the files you own";
    homepage = "https://music-cat.crazylinux.it";
    license = lib.licenses.mit;
    mainProgram = "mcat-gui";
    platforms = lib.platforms.linux;
  };
}
