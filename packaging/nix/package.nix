# Guesthouse's release, unpacked and patched to run on NixOS. A build from source has no Windows display
# driver, as that needs Windows and Microsoft's kit, so this is the release itself and not a rebuild.
{
  lib,
  stdenvNoCC,
  fetchurl,
  autoPatchelfHook,
  patchelfUnstable,
  addDriverRunpath,
  wrapGAppsHook4,
  glib,
  gtk4,
  libadwaita,
  librsvg,
  pipewire,
  libepoxy,
  libdrm,
  libgbm,
  libglvnd,
  libcap_ng,
  libxcb,
  libxkbcommon,
  wayland,
  vulkan-loader,
  fontconfig,
  stdenv,
  # What the app runs. It takes any of the disc makers, and isoinfo comes with cdrkit's.
  qemu-utils,
  _7zz,
  passt,
  runCommand,
  cdrkit,
  swtpm,
  openssl,
  openssh,
  bubblewrap,
  gcc,
  coreutils,
  gnutar,
  procps,
  curl,
}:

let
  # The app runs it as 7z, and 7zz is all the package has.
  sevenZip = runCommand "7z" { } ''
    mkdir -p $out/bin
    ln -s ${_7zz}/bin/7zz $out/bin/7z
  '';
  # What the app runs by name.
  toolPath = lib.makeBinPath [
    qemu-utils
    sevenZip
    passt
    cdrkit
    swtpm
    openssl
    openssh
    bubblewrap
    gcc
    coreutils
    gnutar
    procps
    curl
  ];
  version = "0.24.0";
  # One folder for everything the app finds by where its own program is, as it does with the guest files.
  home = "$out/lib/guesthouse";
  # The macOS part, which other installs fetch the first time a Mac is made. Its programs are built for
  # a system with /lib64's loader, which NixOS hasn't, and even with nix-ld they can't run in the jail.
  # So it comes with the package, patched like the rest, in the program folder where the app looks
  # first. Its number and hash are app-core's macos_part.rs.
  macosPart = fetchurl {
    url = "https://files.ruxn.com/p/guesthouse/guesthouse-macos-part-3-x86_64.tar.xz";
    hash = "sha256-3pUT5edlH9gN0A/rFfyue2DorWSM4BGtwphqZjmoHgk=";
  };
in
stdenvNoCC.mkDerivation {
  pname = "guesthouse";
  inherit version;

  # The copy on pkg.ruxn.com first, then GitHub's. Nix checks the same hash whichever it gets.
  src = fetchurl {
    urls = [
      "https://pkg.ruxn.com/guesthouse/releases/v${version}/guesthouse-${version}-x86_64.tar.xz"
      "https://github.com/ruxnlabs/guesthouse/releases/download/v${version}/guesthouse-${version}-x86_64.tar.xz"
    ];
    hash = "sha256-CzIBSHcKUSwZiLLriwEY+moVOeQ1jv129T5x+SXVw9w=";
  };
  sourceRoot = "guesthouse-${version}-x86_64";

  nativeBuildInputs = [
    # The release's programs break when patchelf 0.15, which is the default, rewrites them.
    patchelfUnstable
    autoPatchelfHook
    addDriverRunpath
    wrapGAppsHook4
  ];

  # What the programs are linked against. The release bundles QEMU's other libraries. GTK and
  # libadwaita are the screen's; the app's window (GPUI) links xkbcommon and XCB.
  buildInputs = [
    glib
    gtk4
    libadwaita
    librsvg
    pipewire
    libepoxy
    libdrm
    libgbm
    libcap_ng
    libxcb
    libxkbcommon
    stdenv.cc.cc.lib
  ];

  # QEMU loads EGL when a machine starts, rather than when it is linked. The app's window opens
  # Wayland's client, Vulkan's loader (which finds the driver through addDriverRunpath's folder) and
  # fontconfig itself.
  runtimeDependencies = [
    libglvnd
    wayland
    vulkan-loader
    fontconfig.lib
  ];

  # The macOS part's QEMU has SDL linked in, and SDL's notes name libraries it may load. autoPatchelf
  # looks for those too, but a Mac's screen goes through D-Bus and never loads them.
  autoPatchelfIgnoreMissingDeps = [
    "libGLES_CM.so.1"
    "libXtst.so.6"
    "libXss.so.1"
    "libdecor-0.so.0"
    "libsteam_api.so"
  ];

  dontConfigure = true;
  dontBuild = true;
  dontStrip = true;
  dontPatchELF = true;
  # The scripts under linux/ run in a guest, where a store path in the first line would lead nowhere.
  dontPatchShebangs = true;
  dontAutoPatchelf = true;
  dontWrapGApps = true;

  installPhase = ''
    runHook preInstall

    mkdir -p ${home} $out/bin $out/share/applications
    # The install script is how the app tells an install of its own from any other, and it updates the
    # first kind. This one is the package manager's to update.
    rm install.sh uninstall.sh
    # These are for install.sh: the second screen is for a GTK older than 4.16 (a release from before
    # the app was GPUI's has a second app instead), and the list is for checking the host's libraries. The
    # app starts guesthouse-screen from its own folder, and the screen has the app's wrapped
    # environment from it, so it needs no wrapper of its own.
    rm -f guesthouse-no-hdr guesthouse-screen-no-hdr
    rm needs-symbols

    mv share/io.github.xnixy.Guesthouse.desktop $out/share/applications/
    mv share/icons $out/share/icons
    rmdir share
    substituteInPlace $out/share/applications/io.github.xnixy.Guesthouse.desktop \
      --replace-fail 'Exec=guesthouse' "Exec=$out/bin/guesthouse"

    cp -r . ${home}
    mkdir ${home}/macos
    tar -xJf ${macosPart} -C ${home}/macos --strip-components=1

    runHook postInstall
  '';

  # Only what runs on this machine. The guest's files (guest/, linux/, display-driver/) are copied into
  # a machine, and QEMU's firmware for other architectures isn't run at all, so none of those are touched.
  postFixup = ''
    host_files=$(find ${home} -maxdepth 1 -type f -perm -u+x \( -name 'guesthouse*' -o -name intel-probe \))
    qemu=${home}/qemu/build
    macos=${home}/macos

    # Apart, as autoPatchelf also takes libraries from the files it patches, and the app mustn't get
    # QEMU's glib in place of the one GTK is built against.
    autoPatchelf $host_files
    autoPatchelf $qemu
    autoPatchelf $macos/qemu $macos/reims-util
    # The bridge helper runs setuid root, so it keeps to libraries in the store. The clock helper runs
    # setuid root too, and gets the driver's folder, which only root can change, for NVIDIA's library.
    addDriverRunpath $host_files $(find $qemu -type f ! -name qemu-bridge-helper) $macos/qemu/bin/qemu-system-x86_64

    makeWrapper ${home}/guesthouse $out/bin/guesthouse \
      "''${gappsWrapperArgs[@]}" \
      --prefix PATH : ${toolPath}
    makeWrapper ${home}/guesthouse-vm $out/bin/guesthouse-vm \
      "''${gappsWrapperArgs[@]}" \
      --prefix PATH : ${toolPath}
  '';

  passthru = {
    inherit toolPath;
    # The card's clock helper comes in the releases after 0.10.0, and the module wraps it only then.
    hasClockHelper = lib.versionOlder "0.10.0" version;
  };

  meta = {
    description = "Windows and Linux machines on KVM, with the real GPU driver";
    homepage = "https://github.com/ruxnlabs/guesthouse";
    license = lib.licenses.gpl2Plus;
    platforms = [ "x86_64-linux" ];
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
    mainProgram = "guesthouse";
  };
}
