{
  lib,
  rustPlatform,
  makeWrapper,
  patchelf,
  pkg-config,
  python3,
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
      ../extensions
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [
    makeWrapper
    patchelf
    pkg-config
  ];
  buildInputs = [
    wayland
    libxkbcommon
  ];

  postInstall = ''
    mkdir -p $out/share/flint/extensions
    cp -R extensions/. $out/share/flint/extensions/
  '';

  postFixup = ''
    patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/flint
    wrapProgram $out/bin/flint --prefix PATH : ${lib.makeBinPath [ python3 ]}
  '';

  passthru = { inherit runtimeLibs; };

  meta = {
    description = "Fast Spotlight-style application launcher for Wayland";
    homepage = "https://github.com/715209/flint";
    mainProgram = "flint";
    platforms = lib.platforms.linux;
  };
}
