{ pkgs, guestPackage ? null }:

let
  kernel = pkgs.linux;
  kernelImageName = if pkgs.stdenv.hostPlatform.isAarch64 then "Image" else "bzImage";
  kernelImage = "${kernel}/${kernelImageName}";
  busybox = pkgs.pkgsStatic.busybox;

  # Base GNU/POSIX runtime tools from /nix/store made available on PATH inside the microVM.
  # Because /nix/store is shared read-only via virtiofs, these are NOT copied into the initrd!
  baseTools = [
    pkgs.bashInteractive
    pkgs.coreutils
    pkgs.findutils
    pkgs.gnugrep
    pkgs.gnused
    pkgs.diffutils
    pkgs.gawk
    pkgs.gnutar
    pkgs.gzip
    pkgs.git
    pkgs.which
  ];

  basePath = pkgs.lib.makeBinPath baseTools;
  bashBin = "${pkgs.bashInteractive}/bin/bash";
  envBin = "${pkgs.coreutils}/bin/env";
  caBundle = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";

  # Resolve the exact minimal set of virtio + filesystem kernel modules and their deps.
  modulesClosure = pkgs.makeModulesClosure {
    rootModules = [
      "virtio_pci"
      "virtio_mmio"
      "virtio_console"
      "fuse"
      "virtiofs"
      "virtio_net"
      "overlay"
      "vsock"
      "vmw_vsock_virtio_transport"
    ];
    kernel = kernel.modules;
    firmware = pkgs.emptyDirectory;
    allowMissing = true;
  };

  initScript = pkgs.writeScript "nix-harness-init" ''
    #!/bin/sh
    export PATH=/bin:/sbin

    # Mount essential kernel filesystems
    /bin/busybox mount -t proc proc /proc
    /bin/busybox mount -t sysfs sysfs /sys
    /bin/busybox mount -t devtmpfs devtmpfs /dev
    /bin/busybox mkdir -p /dev/pts /dev/shm /tmp /run /etc /var/tmp /home/agent /nix/store /workspace /usr/bin
    /bin/busybox mount -t devpts devpts /dev/pts
    /bin/busybox mount -t tmpfs tmpfs /dev/shm
    /bin/busybox mount -t tmpfs tmpfs /tmp
    /bin/busybox mount -t tmpfs tmpfs /run
    /bin/busybox mount -t tmpfs tmpfs /etc
    /bin/busybox mount -t tmpfs tmpfs /var/tmp
    /bin/busybox mount -t tmpfs tmpfs /home/agent
    /bin/busybox chmod 1777 /tmp /var/tmp /dev/shm

    # Load required virtio and filesystem kernel modules
    for mod in virtio_pci virtio_mmio virtio_console fuse virtiofs virtio_net overlay vsock vmw_vsock_virtio_transport; do
      /bin/busybox modprobe "$mod" 2>/dev/null || true
    done

    # Parse kernel command line parameters (nixharness.*)
    GUEST_BIN=""
    BASE_PATH="${basePath}"
    NET_MODE="none"
    MOUNT_RUNTIME="0"
    HOSTNAME_VAL="nix-harness-vm"
    for arg in $(/bin/busybox cat /proc/cmdline); do
      case "$arg" in
        nixharness.guest=*) GUEST_BIN="''${arg#nixharness.guest=}" ;;
        nixharness.base_path=*) BASE_PATH="''${arg#nixharness.base_path=}" ;;
        nixharness.net=*) NET_MODE="''${arg#nixharness.net=}" ;;
        nixharness.runtime=*) MOUNT_RUNTIME="''${arg#nixharness.runtime=}" ;;
        nixharness.hostname=*) HOSTNAME_VAL="''${arg#nixharness.hostname=}" ;;
      esac
    done

    /bin/busybox hostname "$HOSTNAME_VAL"

    # Mount host /nix/store strictly READ-ONLY (nosuid, nodev) over virtiofs
    if ! /bin/busybox mount -t virtiofs -o ro,nosuid,nodev nixstore /nix/store; then
      echo "[nix-harness-init] FATAL: failed to mount virtiofs nixstore -> /nix/store"
      /bin/busybox poweroff -f
    fi

    # Mount workspace READ-WRITE (nosuid, nodev) over virtiofs
    if ! /bin/busybox mount -t virtiofs -o rw,nosuid,nodev workspace /workspace; then
      echo "[nix-harness-init] FATAL: failed to mount virtiofs workspace -> /workspace"
      /bin/busybox poweroff -f
    fi

    # Optional RO mount for development host-built guest binary
    if [ "$MOUNT_RUNTIME" = "1" ]; then
      /bin/busybox mkdir -p /run/nix-harness-bin
      /bin/busybox mount -t virtiofs -o ro,nosuid,nodev runtime /run/nix-harness-bin || true
    fi

    # Standard POSIX entrypoints (/bin/sh and /usr/bin/env) pointing to Nix store tools
    if [ -x "${bashBin}" ]; then
      /bin/busybox ln -sf "${bashBin}" /bin/sh
      /bin/busybox ln -sf "${bashBin}" /bin/bash
    else
      /bin/busybox ln -sf /bin/busybox /bin/sh
    fi
    if [ -x "${envBin}" ]; then
      /bin/busybox ln -sf "${envBin}" /usr/bin/env
    else
      /bin/busybox ln -sf /bin/busybox /usr/bin/env
    fi

    # Minimal /etc configuration (no host secrets ever exposed)
    /bin/busybox mkdir -p /etc/ssl/certs
    if [ -r "${caBundle}" ]; then
      /bin/busybox ln -sf "${caBundle}" /etc/ssl/certs/ca-bundle.crt
      /bin/busybox ln -sf "${caBundle}" /etc/ssl/certs/ca-certificates.crt
    fi

    /bin/busybox cat > /etc/passwd <<'EOF'
    root:x:0:0:root:/root:/bin/sh
    agent:x:1000:1000:AI Agent:/home/agent:/bin/sh
    nobody:x:65534:65534:Nobody:/nonexistent:/bin/sh
    EOF
    /bin/busybox cat > /etc/group <<'EOF'
    root:x:0:
    users:x:100:agent
    agent:x:1000:
    nogroup:x:65534:
    EOF
    /bin/busybox cat > /etc/hosts <<EOF
    127.0.0.1 localhost $HOSTNAME_VAL
    ::1 localhost $HOSTNAME_VAL
    EOF
    /bin/busybox cat > /etc/nsswitch.conf <<'EOF'
    passwd: files
    group: files
    hosts: files dns
    EOF

    # Network configuration: loopback always up; eth0 only when requested
    /bin/busybox ip link set lo up 2>/dev/null || true
    case "$NET_MODE" in
      slirp|user)
        /bin/busybox ip link set eth0 up 2>/dev/null || true
        /bin/busybox ip addr add 10.0.2.15/24 dev eth0 2>/dev/null || true
        /bin/busybox ip route add default via 10.0.2.2 2>/dev/null || true
        echo "nameserver 10.0.2.3" > /etc/resolv.conf
        ;;
      dhcp|passt)
        /bin/busybox ip link set eth0 up 2>/dev/null || true
        /bin/busybox udhcpc -i eth0 -n -q -t 5 -T 1 -s /bin/udhcpc.script 2>/dev/null || true
        ;;
      *)
        : > /etc/resolv.conf
        ;;
    esac

    # Locate the virtio-serial control port named org.nixharness.agent
    PORT_DEV=""
    for i in $(/bin/busybox seq 1 50); do
      for p in /sys/class/virtio-ports/vport*; do
        if [ -r "$p/name" ] && [ "$(/bin/busybox cat "$p/name")" = "org.nixharness.agent" ]; then
          PORT_DEV="/dev/$(/bin/busybox basename "$p")"
          break 2
        fi
      done
      if [ -c /dev/vport0p1 ]; then
        PORT_DEV="/dev/vport0p1"
        break
      fi
      /bin/busybox usleep 50000 2>/dev/null || /bin/busybox sleep 1
    done

    if [ -z "$PORT_DEV" ]; then
      echo "[nix-harness-init] FATAL: virtio-serial port org.nixharness.agent not found"
      /bin/busybox poweroff -f
    fi

    if [ -z "$GUEST_BIN" ]; then
      :
      ${pkgs.lib.optionalString (guestPackage != null) ''GUEST_BIN="${guestPackage}/bin/nix-harness-guest"''}
    fi

    if [ -z "$GUEST_BIN" ] || [ ! -x "$GUEST_BIN" ]; then
      echo "[nix-harness-init] FATAL: guest binary not found or not executable: '$GUEST_BIN'"
      /bin/busybox poweroff -f
    fi

    export HOME=/home/agent
    export TMPDIR=/tmp
    export TERM=xterm-256color
    export LANG=C.UTF-8
    export SSL_CERT_FILE=/etc/ssl/certs/ca-bundle.crt
    export NIX_SSL_CERT_FILE=/etc/ssl/certs/ca-bundle.crt
    export PATH="$BASE_PATH:/bin:/sbin"

    cd /workspace
    "$GUEST_BIN" --port "$PORT_DEV" --workspace /workspace
    EXIT_CODE=$?
    echo "[nix-harness-init] guest daemon exited ($EXIT_CODE), powering off..."
    /bin/busybox sync
    /bin/busybox poweroff -f
  '';

  udhcpcScript = pkgs.writeScript "udhcpc.script" ''
    #!/bin/busybox sh
    case "$1" in
      bound|renew)
        /bin/busybox ip addr flush dev "$interface" 2>/dev/null || true
        /bin/busybox ip addr add "$ip/$mask" dev "$interface" 2>/dev/null || true
        if [ -n "$router" ]; then
          for r in $router; do
            /bin/busybox ip route add default via "$r" dev "$interface" 2>/dev/null || true
          done
        fi
        : > /etc/resolv.conf
        for d in $dns; do
          echo "nameserver $d" >> /etc/resolv.conf
        done
        ;;
    esac
  '';

  initrd = pkgs.runCommand "nix-harness-initrd.cpio.gz" {
    nativeBuildInputs = [
      pkgs.cpio
      pkgs.gzip
      pkgs.xz
      pkgs.zstd
      pkgs.kmod
      pkgs.findutils
    ];
  } ''
    mkdir -p root/bin root/sbin root/dev root/proc root/sys root/tmp root/run \
             root/etc root/var/tmp root/root root/home/agent root/nix/store root/workspace \
             root/usr/bin root/lib/modules

    cp ${busybox}/bin/busybox root/bin/busybox
    chmod 0755 root/bin/busybox
    ln -s busybox root/bin/sh

    cp ${initScript} root/init
    chmod 0755 root/init
    cp ${udhcpcScript} root/bin/udhcpc.script
    chmod 0755 root/bin/udhcpc.script

    # Copy kernel modules and decompress .ko.{xz,zst,gz} so busybox modprobe loads them reliably
    if [ -d ${modulesClosure}/lib/modules ]; then
      cp -rL ${modulesClosure}/lib/modules/* root/lib/modules/
      chmod -R u+w root/lib/modules
      find root/lib/modules -name '*.ko.xz' -exec xz -d {} +
      find root/lib/modules -name '*.ko.zst' -exec zstd -d --rm {} +
      find root/lib/modules -name '*.ko.gz' -exec gzip -d {} +
      depmod -b root ${kernel.modDirVersion}
    fi

    # Build-time invariants: verify /init shebang starts at byte 0, syntax is valid, and virtio modules exist
    head -n 1 root/init | grep -q '^#!'
    sh -n root/init
    test -n "$(find root/lib/modules -name '*virtiofs*.ko')"
    test -n "$(find root/lib/modules -name '*virtio_console*.ko')"

    (cd root && find . -print0 | sort -z | cpio --null -o -H newc --reproducible | gzip -6) > "$out"
  '';

  manifest = pkgs.writeText "manifest.json" (builtins.toJSON {
    kernelVersion = kernel.version;
    modDirVersion = kernel.modDirVersion;
    kernel = kernelImage;
    initrd = "${initrd}";
    basePath = basePath;
    bash = bashBin;
    env = envBin;
    caBundle = caBundle;
    defaultGuestBin = if guestPackage != null then "${guestPackage}/bin/nix-harness-guest" else null;
  });
in
pkgs.runCommand "nix-harness-microvm-image" {
  passthru = {
    inherit kernel initrd basePath bashBin envBin caBundle baseTools;
  };
} ''
  mkdir -p "$out"
  ln -s ${kernelImage} "$out/kernel"
  ln -s ${kernelImage} "$out/bzImage"
  ln -s ${initrd} "$out/initrd"
  cp ${manifest} "$out/manifest.json"
  printf '%s\n' '${basePath}' > "$out/base-path"
''
