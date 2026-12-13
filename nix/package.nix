{
  lib,
  rustPlatform,
  patchelf,
  wayland,
  libxkbcommon,
}:

let
  cargoToml = lib.importTOML ../Cargo.toml;
  # Loaded with dlopen at runtime, so they have to be on the binary's rpath.
  runtimeLibs = [
    wayland
    libxkbcommon
  ];
in
rustPlatform.buildRustPackage {
  pname = cargoToml.package.name;
  inherit (cargoToml.package) version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
      ../assets
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [ patchelf ];
  buildInputs = runtimeLibs;

  postFixup = ''
    patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/flint
  '';

  passthru = { inherit runtimeLibs; };

  meta = {
    description = "Fast Spotlight-style application launcher for Wayland";
    homepage = "https://github.com/715209/flint";
    mainProgram = "flint";
    platforms = lib.platforms.linux;
  };
}
