{
  cpio,
  ncurses,
  pkgsCross,
  runCommand,
  libappsSrc,
}:
let
  # Use pkgsCross.musl32 instead of pkgsi686Linux.pkgsStatic because its
  # i686-unknown-linux-musl cross-toolchain is cached on cache.nixos.org.
  inherit (pkgsCross) musl32;

  mkStaticBin =
    pkg: extraFlags:
    pkg.overrideAttrs (old: {
      configureFlags =
        (old.configureFlags or [ ])
        ++ [
          "CFLAGS=-Os -ffunction-sections -fdata-sections"
          "LDFLAGS=-static -Wl,--gc-sections"
        ]
        ++ extraFlags;
      hardeningDisable = (old.hardeningDisable or [ ]) ++ [
        "bindnow"
        "pic"
        "relro"
      ];
      dontPatchELF = true;
      stripAllList = [ "bin" ];
      __structuredAttrs = true;
    });

  guestNcurses =
    (musl32.ncurses.override {
      enableStatic = true;
      withCxx = false;
    }).overrideAttrs
      (old: {
        configureFlags = (old.configureFlags or [ ]) ++ [
          "CFLAGS=-Os -ffunction-sections -fdata-sections"
        ];
      });

  guestNano =
    mkStaticBin
      (musl32.nano.override {
        ncurses = guestNcurses;
        enableNls = false;
        file = null;
      })
      [
        "CPPFLAGS=-I${guestNcurses.dev}/include -I${guestNcurses.dev}/include/ncursesw"
        "LIBS=-L${guestNcurses}/lib -lncursesw"
        "--disable-histories"
        "--disable-mouse"
        "--disable-operatingdir"
        "--disable-speller"
      ];

  guestBusybox = musl32.busybox.override {
    enableStatic = true;
  };

  guestMsmtp =
    (mkStaticBin
      (musl32.msmtp.override {
        withScripts = false;
        withKeyring = false;
      })
      [
        "--without-tls"
        "--without-libgsasl"
        "--without-libidn"
        "--disable-nls"
      ]
    ).overrideAttrs
      { buildInputs = [ ]; };

  guestSocat =
    (mkStaticBin musl32.socat [
      "--disable-openssl"
      "--disable-readline"
      "--disable-libwrap"
      "--disable-fips"
    ]).overrideAttrs
      { buildInputs = [ ]; };

  readelf = "${musl32.stdenv.cc.bintools.bintools}/bin/${musl32.stdenv.cc.targetPrefix}readelf";
in
runCommand "www-v86-initramfs.cpio"
  {
    nativeBuildInputs = [ cpio ];
  }
  ''
    mkdir -p root/{bin,dev,etc/init.d,proc,root,run,sys,tmp,usr/share/nano,usr/share/terminfo}

    cp -a ${guestBusybox}/bin/. root/bin/
    chmod u+w root/bin
    ln -s ../bin root/usr/bin
    ln -s bin root/sbin
    ln -s ../bin root/usr/sbin

    install -Dm755 ${guestNano}/bin/nano root/bin/nano
    install -Dm644 -t root/usr/share/nano "${guestNano}"/share/nano/{default,email,nanorc,sh}.nanorc
    printf 'include "/usr/share/nano/*.nanorc"\n' > root/etc/nanorc

    for term in d/dumb l/linux v/vt100 x/xterm x/xterm-256color; do
      install -Dm644 "${ncurses}/share/terminfo/$term" "root/usr/share/terminfo/$term"
    done

    install -Dm755 -t root/bin \
      "${libappsSrc}/hterm/etc/hterm-show-file.sh" \
      "${libappsSrc}/hterm/etc/osc52.sh"

    rm -f root/bin/sendmail
    install -Dm755 ${guestMsmtp}/bin/msmtp root/bin/msmtp
    ln -s msmtp root/bin/sendmail
    install -Dm755 ${guestSocat}/bin/socat root/bin/socat

    cat > root/bin/smtp-bridge <<'EOF'
    #!/bin/sh
    exec 3<>/dev/ttyS0
    stty raw -echo min 0 time 0 <&3
    cat <&3 >/dev/null
    stty min 1 <&3
    dd if=/dev/zero bs=1 count=1 >&3 2>/dev/null
    exec socat -T 35 - /proc/self/fd/3 2>/dev/null
    EOF
    chmod 0755 root/bin/smtp-bridge

    for bin in root/bin/busybox root/bin/nano root/bin/msmtp root/bin/socat; do
      "${readelf}" -h "$bin" | grep -q 'Class:[[:space:]]*ELF32' || {
        echo "$bin is not ELF32" >&2
        exit 1
      }
      "${readelf}" -h "$bin" | grep -q 'Machine:[[:space:]]*Intel 80386' || {
        echo "$bin is not i386" >&2
        exit 1
      }
      if "${readelf}" -l "$bin" | grep -q 'INTERP'; then
        echo "$bin is dynamically linked (has INTERP segment)" >&2
        exit 1
      fi
    done

    printf 'default: sebastian@www.sebastianrasor.com\n' > root/etc/aliases
    cat > root/etc/msmtprc <<'EOF'
    account default
    socket /run/smtp.sock
    from root@www
    set_from_header off
    aliases /etc/aliases
    timeout 30
    logfile -
    logfile_time_format none
    EOF

    printf 'root:x:0:0:root:/root:/bin/sh\n' > root/etc/passwd
    printf 'root:x:0:\n' > root/etc/group
    cat > root/etc/profile <<'EOF'
    export HISTFILE=/tmp/.ash_history
    export EDITOR=nano
    export VISUAL=nano
    export PAGER=less
    cd "$HOME" 2>/dev/null || true
    EOF

    cat > root/etc/init.d/rcS <<'EOF'
    #!/bin/sh
    /bin/mount -t proc proc /proc
    /bin/mount -t sysfs sysfs /sys
    /bin/mount -t devtmpfs devtmpfs /dev
    /bin/mount -t 9p -o trans=virtio,version=9p2000.L,msize=131072,cache=loose host9p /root
    free_mb=$(/bin/awk '/^MemFree:/ { m = int($2 / 1024) - 4; print (m > 0 ? m : 0) }' /proc/meminfo)
    if [ "$free_mb" -gt 0 ]; then
      /bin/dd if=/dev/zero of=/tmp/.zero bs=1M count="$free_mb" 2>/dev/null || true
      /bin/rm -f /tmp/.zero
    fi
    EOF
    chmod 0755 root/etc/init.d/rcS

    cat > root/etc/inittab <<'EOF'
    ::sysinit:/etc/init.d/rcS
    ::respawn:/bin/socat UNIX-LISTEN:/run/smtp.sock,mode=0666,fork,max-children=1,unlink-early EXEC:/bin/smtp-bridge 2>/dev/null
    hvc0::respawn:-/bin/sh
    EOF

    (
      cd root
      find . -exec touch -h -d '@0' {} +
      find . -print0 | sort -z | cpio --null -o -H newc -R 0:0 --reproducible > "$out"
    )
  ''
