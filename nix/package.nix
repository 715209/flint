{
  lib,
  rustPlatform,
  patchelf,
  pkg-config,
  wayland,
  libxkbcommon,
  vulkan-loader,
  libGL,
  wtype,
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
      ../LICENSE-APACHE
      ../LICENSE-MIT
      ../src
      ../assets
      ../crates
      ../extensions
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;
  cargoBuildFlags = [ "--workspace" ];
  cargoTestFlags = [ "--workspace" ];

  nativeBuildInputs = [
    patchelf
    pkg-config
  ];
  buildInputs = [
    wayland
    libxkbcommon
  ];

  # Types and pastes into the window under the launcher.
  env.FLINT_WTYPE = lib.getExe wtype;

  postInstall = ''
    mkdir -p $out/share/flint/extensions
    cp -R extensions/. $out/share/flint/extensions/
    rm -f $out/bin/flint-ext-hello
    install -Dm644 -t $out/share/doc/flint LICENSE-APACHE LICENSE-MIT
  '';

  postFixup = ''
    patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/flint
  '';

  passthru = { inherit runtimeLibs; };

  meta = {
    description = "Fast, keyboard-driven launcher for Wayland";
    homepage = "https://github.com/715209/flint";
    license = with lib.licenses; [
      mit
      asl20
    ];
    mainProgram = "flint";
    platforms = lib.platforms.linux;
  };
}
