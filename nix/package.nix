{
  lib,
  rustPlatform,
  patchelf,
  pkg-config,
  procps,
  wayland,
  libxkbcommon,
  vulkan-loader,
  libGL,
}:

let
  cargoToml = lib.importTOML ../Cargo.toml;
  # Loaded with dlopen at runtime, so they have to be on the binary's rpath.
  # vulkan-loader and libGL are for the wgpu renderer (Vulkan, then GLES).
  runtimeLibs = [
    wayland
    libxkbcommon
    vulkan-loader
    libGL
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

  nativeBuildInputs = [
    patchelf
    pkg-config
  ];
  buildInputs = [
    wayland
    libxkbcommon
  ];

  # The launch test runs `ps`, which the build sandbox does not provide.
  nativeCheckInputs = [ procps ];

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
