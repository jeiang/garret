# The Blood compiler, from its release archives. Nixpkgs has no package.
{ lib, stdenv, fetchurl, makeWrapper, patchelf, llvmPackages }:
let
  version = "0.0.20";
  archives = {
    x86_64-linux = { host = "linux-x86_64"; hash = "sha256-hMVuuvkEPev7NG7LHhRjv+WPla1TOITysmuJDX19kcc="; };
    aarch64-linux = { host = "linux-arm64"; hash = "sha256-CnQ6dSvJV3u4jztKc8oVkCX1OX2JN1TIaK2uwXmbKAw="; };
    aarch64-darwin = { host = "macos-arm64"; hash = "sha256-N9yIOi13pTMVJjMdo6/BDteW66rnOcXWduBWFPPNTZI="; };
  };
  archive = archives.${stdenv.hostPlatform.system};
in
stdenv.mkDerivation {
  pname = "blood";
  inherit version;
  src = fetchurl {
    url = "https://github.com/anomalyco/blood/releases/download/v${version}/blood-${version}-${archive.host}.tar.gz";
    inherit (archive) hash;
  };
  sourceRoot = ".";
  nativeBuildInputs = [ makeWrapper ] ++ lib.optional stdenv.hostPlatform.isLinux patchelf;
  dontConfigure = true;
  dontBuild = true;
  # std-store files are named by their own hash, so nothing may rewrite them.
  dontFixup = true;
  installPhase = ''
    mkdir -p $out/libexec/blood $out/bin
    cp -R blood blood-dev std-store $out/libexec/blood/
  '' + lib.optionalString stdenv.hostPlatform.isLinux ''
    for exe in blood blood-dev; do
      patchelf --set-interpreter "$(cat $NIX_CC/nix-support/dynamic-linker)" \
        --set-rpath ${lib.makeLibraryPath [ stdenv.cc.libc ]} $out/libexec/blood/$exe
    done
  '' + ''
    makeWrapper $out/libexec/blood/blood $out/bin/blood \
      --set-default BLOOD_CC ${llvmPackages.clang}/bin/clang
  '';
  meta = {
    description = "Compiler and tools for the Blood language";
    homepage = "https://blood-lang.org";
    license = lib.licenses.mit;
    mainProgram = "blood";
    platforms = lib.attrNames archives;
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
  };
}
