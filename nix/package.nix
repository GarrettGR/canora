{
  lib,
  stdenv,
  craneLib,
  pkg-config,
  cmake,
  perl,
  python3,
  openssl,
  fontconfig,
  freetype,
  libpulseaudio,
  libxkbcommon,
  dbus,
  wayland,
  vulkan-loader,
  libGL,
  libx11,
  libxcursor,
  libxi,
  libxrandr,
  # Spotify client identifier compiled into the binary (see build.rs). Empty
  # means none: playback works, but the Web API refuses most requests.
  spotifyClientId ? "",
}:

let
  src = lib.cleanSourceWith {
    src = ../.;
    filter =
      path: type:
      (craneLib.filterCargoSources path type)
      || lib.hasInfix "/assets/" path
      || lib.hasInfix "/migrations/" path
      || lib.hasInfix "/.sqlx/" path;
    name = "source";
  };

  # Libraries loaded with dlopen at run time by winit and wgpu.
  runtimeLibs = [
    wayland
    libxkbcommon
    vulkan-loader
    libGL
    libx11
    libxcursor
    libxi
    libxrandr
  ];

  commonArgs = {
    inherit src;
    strictDeps = true;

    nativeBuildInputs = [
      pkg-config
      cmake
      perl
      python3
    ];

    buildInputs = [
      openssl
      fontconfig
      freetype
      libpulseaudio
      libxkbcommon
      dbus
    ];

    # sqlx checks queries against the checked-in .sqlx directory.
    SQLX_OFFLINE = "true";
    SPOTIFY_CLIENT_ID = spotifyClientId;
  };

  cargoArtifacts = craneLib.buildDepsOnly commonArgs;
in
craneLib.buildPackage (
  commonArgs
  // {
    inherit cargoArtifacts;

    doCheck = false;

    postFixup = lib.optionalString stdenv.hostPlatform.isLinux ''
      patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/canora
    '';

    meta = {
      description = "A small, fast Spotify client";
      homepage = "https://github.com/GarrettGR/canora";
      license = lib.licenses.asl20;
      mainProgram = "canora";
      platforms = lib.platforms.linux;
    };
  }
)
