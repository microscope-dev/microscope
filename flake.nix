{
  description = "microscope debugger development environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    # Zig moves faster than the main pin; pinned separately so bumping it never moves Node/DuckDB.
    nixpkgs-zig.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    advisory-db = {
      url = "github:rustsec/advisory-db";
      flake = false;
    };
  };

  outputs = { self, nixpkgs, nixpkgs-zig, rust-overlay, advisory-db }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };
      # The supported Zig release. Fixtures, the std visualizers, and the DW_AT_producer
      # check in scripts/build_fixtures.py all target exactly this version.
      zigVersion = "0.17.1";
      mkZig = targetSystem:
        let package = (import nixpkgs-zig { system = targetSystem; }).zig_0_17;
        in assert package.version == zigVersion; package;
      zig = mkZig system;
      mkRust = targetPkgs: targets: targetPkgs.rust-bin.nightly."2026-07-11".minimal.override {
        extensions = [ "clippy" "miri" "rust-src" "rustfmt" ];
        inherit targets;
      };
      rustWith = mkRust pkgs;
      # wasm32 builds the browser's capture engine (crates/microscope-wasm);
      # aarch64-apple-darwin allows Linux CI to cross-check portable crates.
      rust = rustWith [ "x86_64-unknown-linux-musl" "wasm32-unknown-unknown" "aarch64-apple-darwin" ];
      mkCargoNextest = targetPkgs: targetPkgs.cargo-nextest.overrideAttrs (final: _: {
        version = "0.9.150";
        src = targetPkgs.fetchFromGitHub {
          owner = "nextest-rs";
          repo = "nextest";
          tag = "cargo-nextest-${final.version}";
          hash = "sha256-8smZD0W9pcVEDnOHt5AOMpWkP5TawOGxsDksoKcb4Ys=";
        };
        cargoDeps = targetPkgs.rustPlatform.fetchCargoVendor {
          inherit (final) src;
          hash = "sha256-rY+6iJXf7j2Uz1Q7MtbntkBxYCDr+WaP9DUxm6P3hZ4=";
        };
      });
      cargo-nextest = mkCargoNextest pkgs;
      # Always the latest point release: the older ones lack security fixes.
      mkGoStable = targetPkgs: targetPkgs.go.overrideAttrs (_final: previous: {
        version = "1.27.5";
        src = targetPkgs.fetchurl {
          url = "https://go.dev/dl/go1.27.5.src.tar.gz";
          hash = "sha256-cri6xmlmaxpycG8HA7q/iTbzFhg6/UzcR5rbKlmzR3k=";
        };

        patches = builtins.filter
          (patch: !(targetPkgs.lib.hasInfix "go_no_vendor_checks" (toString patch)))
          previous.patches;
      });
      goStable = mkGoStable pkgs;

      # The next Go, for a few test programs. Take it from nixpkgs once it is there.
      goNext = pkgs.runCommand "go-1.28rc1" {
        src = pkgs.fetchurl {
          url = "https://go.dev/dl/go1.28rc1.linux-amd64.tar.gz";
          sha256 = "5c92e3a1f302de11de60a77b8ce7947f5ac9af3b9b42902b105ea480ccc62665";
        };
      } ''
        mkdir "$out"
        tar -xzf "$src" -C "$out" --strip-components=1 \
          --exclude=go/api --exclude=go/doc --exclude=go/misc --exclude=go/test
      '';

      libcxx = pkgs.llvmPackages.libcxx;
      clangLibcxx = pkgs.writeShellScriptBin "clang++-libc++" ''
        exec ${pkgs.clang}/bin/clang++ -stdlib=libc++ -nostdinc++ \
          -isystem ${libcxx.dev}/include/c++/v1 \
          -L${libcxx}/lib -Wl,-rpath,${libcxx}/lib "$@"
      '';

      musl64 = pkgs.pkgsCross.musl64;

      pkgsStatic = pkgs.pkgsStatic;
      # nixpkgs is still on 1.5.5.
      duckdbVersion = "2.0.1";
      duckdbRelease = targetPkgs: package: package.overrideAttrs (old: {
        version = duckdbVersion;
        rev = "8d78114e90a53823803660bf821f6073ac87da8c";
        src = targetPkgs.fetchFromGitHub {
          owner = "duckdb";
          repo = "duckdb";
          tag = "v${duckdbVersion}";
          hash = "sha256-DJx1RsCwTIhuoSaNfqUIpDIkQ3YIOYbvGTgufBTalmk=";
        };
        doInstallCheck = false;
      });
      duckdbGlibc = duckdbRelease pkgs pkgs.duckdb;
      muslPicGccCc = pkgsStatic.stdenv.cc.cc.overrideAttrs (old: {
        configureFlags = (old.configureFlags or [ ]) ++ [
          "--enable-default-pie"
          "--with-pic"
        ];
        preConfigure = (old.preConfigure or "") + ''
          EXTRA_FLAGS_FOR_TARGET="''${EXTRA_FLAGS_FOR_TARGET:-} -fPIC"
        '';
      });
      duckdbStaticExtConfig = pkgs.writeText "microscope-duckdb-extensions.cmake" ''
        duckdb_extension_load(core_functions)
        duckdb_extension_load(json)
      '';
      duckdbStaticMusl = (duckdbRelease pkgs pkgsStatic.duckdb).overrideAttrs (old: {
        pname = "duckdb-static-musl";
        doInstallCheck = false;
        buildInputs = [ ];
        cmakeFlags = [
          "-DBUILD_SHARED_LIBS=OFF"
          "-DBUILD_SHELL=OFF"
          "-DBUILD_UNITTESTS=OFF"
          "-DBUILD_ODBC_DRIVER=FALSE"
          "-DJDBC_DRIVER=FALSE"
          "-DENABLE_EXTENSION_LOAD=OFF"
          "-DENABLE_BUILTIN_HTTPLIB=OFF"
          "-DENABLE_JEMALLOC=OFF"
          "-DDUCKDB_EXTENSION_CONFIGS=${duckdbStaticExtConfig}"
          "-DSKIP_EXTENSIONS=parquet;icu;autocomplete;tpch;tpcds"
          "-DCMAKE_POSITION_INDEPENDENT_CODE=ON"
          "-DCMAKE_C_FLAGS=-fPIC"
          "-DCMAKE_CXX_FLAGS=-fPIC"
          "-DOVERRIDE_GIT_DESCRIBE=v${old.version}-0-g${old.rev}"
        ];
        ninjaFlags = [
          "duckdb_static"
          "core_functions_extension"
          "json_extension"
        ];
        installPhase = ''
          runHook preInstall
          mkdir -p "$out" "$lib/lib" "$dev/include"
          cp -r ../src/include/duckdb.h ../src/include/duckdb.hpp ../src/include/duckdb "$dev/include/"
          mri=$(mktemp)
          echo "CREATE $lib/lib/libduckdb_static.a" > "$mri"
          find . -name 'lib*.a' | sort | while read -r a; do
            echo "ADDLIB $a" >> "$mri"
          done
          echo "SAVE" >> "$mri"
          echo "END" >> "$mri"
          "$AR" -M < "$mri"
          # Registers the extensions before main. Nothing refers to it, so it is linked whole.
          sed -e 's/@LINK_EXTENSION_LIST@/core_functions json/' \
            -e 's/@DESCRIBE_DECLARATIONS@/int32_t duckdb_extension_core_functions_describe(duckdb_extension_descriptor *); int32_t duckdb_extension_json_describe(duckdb_extension_descriptor *);/' \
            -e 's/@DESCRIBE_REGISTRATIONS@/result |= duckdb_register_static_extension(duckdb_extension_core_functions_describe); result |= duckdb_register_static_extension(duckdb_extension_json_describe);/' \
            ../extension/loader/static_extension_loader.c.in > loader.c
          "$CC" -fPIC -DDUCKDB_STATIC_BUILD -I../src/include -c loader.c -o loader.o
          "$CXX" -fPIC -DDUCKDB_STATIC_BUILD -I../src/include -c ../extension/loader/static_extension_autoregister.cpp -o autoregister.o
          "$AR" rcs "$lib/lib/libduckdb_static_extension_loader.a" loader.o autoregister.o
          runHook postInstall
        '';
      });
      muslGcc = pkgs.writeShellScriptBin "musl-gcc" ''
        exec ${musl64.stdenv.cc}/bin/x86_64-unknown-linux-musl-gcc "$@"
      '';
      muslClang = pkgs.writeShellScriptBin "musl-clang" ''
        exec ${pkgs.llvmPackages.clang-unwrapped}/bin/clang \
          --target=x86_64-unknown-linux-musl \
          -resource-dir=${pkgs.llvmPackages.clang-unwrapped.lib}/lib/clang/${pkgs.lib.versions.major pkgs.llvmPackages.clang-unwrapped.version} \
          --gcc-toolchain=${pkgsStatic.stdenv.cc.cc} \
          --unwindlib=none \
          -B${pkgsStatic.stdenv.cc.bintools.bintools}/bin \
          -B${pkgsStatic.musl}/lib \
          -isystem ${pkgsStatic.musl.dev}/include \
          -L${pkgsStatic.musl}/lib \
          -L${pkgsStatic.stdenv.cc.cc.lib}/x86_64-unknown-linux-musl/lib \
          "$@"
      '';

      ubuntuPackage = name: version: hash: pkgs.fetchurl {
        urls = [
          "https://launchpad.net/ubuntu/+archive/primary/+files/${name}_${version}_amd64.deb"
          "http://archive.ubuntu.com/ubuntu/pool/main/g/glibc/${name}_${version}_amd64.deb"
        ];
        inherit hash;
      };
      ubuntuGlibc = { version, package, runtime, development }: pkgs.runCommand "ubuntu-glibc-${version}" {
        runtime = ubuntuPackage "libc6" package runtime;
        development = ubuntuPackage "libc6-dev" package development;
        nativeBuildInputs = [ pkgs.binutils pkgs.zstd ];
      } ''
        unpack() { mkdir "$2"; (cd "$2" && ar x "$1" && tar xf data.tar.*); }
        unpack "$runtime" runtime
        unpack "$development" development
        mkdir -p "$out/dev"
        mv runtime/lib/x86_64-linux-gnu "$out/lib"
        cd development/usr/lib/x86_64-linux-gnu
        for file in Scrt1.o crti.o crtn.o libc_nonshared.a libpthread_nonshared.a; do
          if [ -e "$file" ]; then cp "$file" "$out/dev"; fi
        done
      '';
      ubuntuGlibcs = pkgs.linkFarm "ubuntu-glibc" (map
        (release: { name = release.version; path = ubuntuGlibc release; })
        [
          {
            version = "2.27";
            package = "2.27-3ubuntu1.6";
            runtime = "sha256-W4E9RRJJHNj7MLLrkZI0nudf/jyfIa4TbMeyQp9ww7I=";
            development = "sha256-lq59LPOPBUfKPMyzNEyIAv31vNccS22a7QlVisjMh9s=";
          }
          {
            version = "2.31";
            package = "2.31-0ubuntu9.18";
            runtime = "sha256-GyKBqsSTXf6h+J38GeRF/btFMDICr2BnnMuL8DXwgaA=";
            development = "sha256-EQKZAPIxW5POSHeSrhvxXwkn5eUIgMCR5qRAsU1OFko=";
          }
          {
            version = "2.35";
            package = "2.35-0ubuntu3.15";
            runtime = "sha256-eeNSViJ+FqYHwVTN6412/xLSDjHeKG6n/ZrTuW/gRS0=";
            development = "sha256-zlGuIzqfgAoEDeLQzVmD74b1WMYjs0LICUIwHX9FP0g=";
          }
        ]);

      cpythonNixpkgs = version: package: pkgs.linkFarm "cpython-${version}" [
        { name = "python"; path = "${package}/bin/python${version}"; }
        { name = "include"; path = "${package}/include/python${version}"; }

        { name = "debug"; path = "${package.debug}"; }
      ];

      cpythonNumpy = version: package: pkgs.linkFarm "cpython-${version}" [
        { name = "python"; path = "${package}/bin/python${version}"; }
        { name = "include"; path = "${package}/include/python${version}"; }
        { name = "debug"; path = "${package.debug}"; }
        { name = "site"; path = "${package.pkgs.numpy}/${package.sitePackages}"; }
      ];

      fixDynstr = pkgs.writeText "fix-dynstr.py" ''
        import struct
        import sys

        path = sys.argv[1]
        with open(path, "r+b") as f:
            data = bytearray(f.read())
            phoff, = struct.unpack_from("<Q", data, 0x20)
            shoff, = struct.unpack_from("<Q", data, 0x28)
            phentsize, phnum = struct.unpack_from("<HH", data, 0x36)
            shentsize, shnum, shstrndx = struct.unpack_from("<HHH", data, 0x3A)
            loads = []
            for i in range(phnum):
                p = phoff + i * phentsize
                ptype, = struct.unpack_from("<I", data, p)
                if ptype == 1:  # PT_LOAD
                    offset, vaddr, _, filesz = struct.unpack_from("<QQQQ", data, p + 8)
                    loads.append((offset, vaddr, filesz))
            names, = struct.unpack_from("<Q", data, shoff + shstrndx * shentsize + 24)
            for i in range(shnum):
                s = shoff + i * shentsize
                start = names + struct.unpack_from("<I", data, s)[0]
                name = bytes(data[start:data.index(b"\0", start)])
                if name != b".dynstr":
                    continue
                addr, = struct.unpack_from("<Q", data, s + 16)
                for offset, vaddr, filesz in loads:
                    if vaddr <= addr < vaddr + filesz:
                        struct.pack_into("<Q", data, s + 24, offset + addr - vaddr)
            f.seek(0)
            f.write(data)
      '';

      # patchelf 0.19 lays a non-PIE binary out wrongly when one run moves both
      # its interpreter and its dynamic section: the loader finds .dynamic on a
      # read-only page and crashes before main. Moving the dynamic section first
      # avoids that, and running the result fails the build on any bad layout.
      setInterpreterAndRpath = { interpreter, rpath, binary }: ''
        patchelf --set-rpath ${rpath} ${binary}
        patchelf --set-interpreter ${interpreter} ${binary}
        ${binary} --version
      '';

      cpythonStandalone = { binary, url, hash }: pkgs.runCommand "cpython-${binary}" {
        src = pkgs.fetchurl { inherit url hash; };
        nativeBuildInputs = [ pkgs.gnutar pkgs.gzip pkgs.patchelf ];
        dontStrip = true;
        dontPatchELF = true;
        dontFixup = true;
      } ''
        mkdir -p $out/install
        tar xzf $src -C $out/install --strip-components=1
        real=$(readlink -f $out/install/bin/${binary})
        ${pkgs.python3}/bin/python3 ${fixDynstr} "$real"
        patchelf --set-interpreter ${pkgs.glibc}/lib/ld-linux-x86-64.so.2 "$real"
        # The stripped archives carry no bytecode, and the store is read-only,
        # so without this every process compiled each module it imported and
        # could not keep the result. The store's files never change, so the
        # bytecode is not checked against them, which the store's fixed
        # mtimes could not do. Marshal marks an object it may refer back to by
        # its reference count, which the cycle collector changes, and the
        # free-threaded build's bytecode differed between two builds until
        # the collector was turned off for the compile.
        "$real" -c 'import compileall, gc, sys; gc.disable(); sys.exit(not compileall.main())' \
          -q -o 0 -o 1 -o 2 --invalidation-mode unchecked-hash $out/install/lib/${binary}
        ln -s install/bin/${binary} $out/python
        ln -s install/include/${binary} $out/include
      '';

      cpythonDistribution = { version, debs }: pkgs.runCommand "cpython-distribution-${version}" {
        debs = map pkgs.fetchurl debs;
        nativeBuildInputs = [ pkgs.binutils pkgs.gnutar pkgs.xz pkgs.zstd pkgs.patchelf ];
        dontStrip = true;
        dontPatchELF = true;
        dontFixup = true;
      } ''
        mkdir -p $out/root
        for deb in $debs; do
          unpack=$(mktemp -d)
          (cd "$unpack" && ar x "$deb" && tar xf data.tar.*)
          cp -a "$unpack"/. $out/root/
          rm -rf "$unpack"
        done
        libdirs=$out/root/usr/lib/x86_64-linux-gnu
        ${setInterpreterAndRpath {
          interpreter = "$libdirs/ld-linux-x86-64.so.2";
          rpath = "$libdirs";
          binary = "$out/root/usr/bin/python${version}";
        }}
        # A library's own dependencies are searched only in its RUNPATH, so each
        # library in the root names the root's directory, not the host's.
        find $out/root/usr/lib/x86_64-linux-gnu -maxdepth 1 -name '*.so*' -type f ! -name 'ld-linux*' -exec patchelf --set-rpath $libdirs {} \;
        for so in $out/root/usr/lib/python${version}/lib-dynload/*.so; do
          patchelf --set-rpath $libdirs "$so"
        done
        ln -s root/usr/bin/python${version} $out/python
        ln -s root/usr/include/python${version} $out/include
        # Python.h includes pyconfig.h through its multiarch path, so the
        # compiler needs the root's include directory itself, not just the
        # python directory.
        mkdir $out/include-arch
        ln -s ../root/usr/include/x86_64-linux-gnu $out/include-arch/x86_64-linux-gnu
      '';
      debianDebs = import ./nix/debian-python-debs.nix;
      cpython = pkgs.linkFarm "cpython" [
        { name = "3.12"; path = cpythonNumpy "3.12" pkgs.python312; }
        { name = "3.13"; path = cpythonNumpy "3.13" pkgs.python313; }
        { name = "3.14"; path = cpythonNumpy "3.14" pkgs.python314; }
        { name = "3.14t"; path = cpythonNixpkgs "3.14t" pkgs.python314FreeThreading; }
        {
          name = "3.15";
          path = cpythonStandalone {
            binary = "python3.15";
            url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261013/cpython-3.15.0%2B20261013-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz";
            hash = "sha256-aXQNzZs0gLPVN2Dy07dVgq2xT6VENGKN6jJIDd7eVCo=";
          };
        }
        {
          name = "3.15t";
          path = cpythonStandalone {
            binary = "python3.15t";
            url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261013/cpython-3.15.0%2B20261013-x86_64-unknown-linux-gnu-freethreaded-install_only_stripped.tar.gz";
            hash = "sha256-r9AgpIDOF2fWrBtW6XtZxsBvheOpWkL2muFG0loHaJ4=";
          };
        }
        {
          name = "standalone-3.14";
          path = cpythonStandalone {
            binary = "python3.14";
            url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261013/cpython-3.14.8%2B20261013-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz";
            hash = "sha256-2PqhtYhQa54+Wj9XgHuwVtU0oWQaaxDRW26j8LQTuWA=";
          };
        }
        { name = "debian-3.13"; path = cpythonDistribution { version = "3.13"; debs = debianDebs; }; }
      ];

      nodeNixpkgs = line: package: pkgs.linkFarm "node-nixpkgs-${line}" [
        { name = "node"; path = "${package}/bin/node"; }
        { name = "include"; path = "${package}/include/node"; }
        { name = "bin"; path = "${package}/bin"; }
      ];

      nodeOfficial = { version, hash }: pkgs.runCommand "node-official-${version}" {
        src = pkgs.fetchurl {
          url = "https://nodejs.org/dist/v${version}/node-v${version}-linux-x64.tar.xz";
          inherit hash;
        };
        nativeBuildInputs = [ pkgs.gnutar pkgs.xz pkgs.patchelf ];
        dontStrip = true;
        dontPatchELF = true;
        dontFixup = true;
      } ''
        mkdir -p $out/release
        tar xJf $src -C $out/release --strip-components=1 node-v${version}-linux-x64/bin/node node-v${version}-linux-x64/include
        ${setInterpreterAndRpath {
          interpreter = "${pkgs.glibc}/lib/ld-linux-x86-64.so.2";
          rpath = "${pkgs.glibc}/lib:${pkgs.stdenv.cc.cc.lib}/lib";
          binary = "$out/release/bin/node";
        }}
        ln -s release/bin/node $out/node
        ln -s release/include/node $out/include
      '';

      nodeDebian = { version, debs }: pkgs.runCommand "node-debian-${version}" {
        debs = map pkgs.fetchurl debs;
        nativeBuildInputs = [ pkgs.binutils pkgs.gnutar pkgs.xz pkgs.zstd ];
        dontStrip = true;
        dontPatchELF = true;
        dontFixup = true;
      } ''
        mkdir -p $out/root
        for deb in $debs; do
          unpack=$(mktemp -d)
          (cd "$unpack" && ar x "$deb" && tar xf data.tar.*)
          rm "$unpack"/data.tar.* "$unpack"/control.tar.* "$unpack"/debian-binary
          cp -a "$unpack"/. $out/root/
          rm -rf "$unpack"
        done
        # Debian's loader finds libraries through the cache before its own
        # directories, which the host need not have, so the cache names the
        # root's files by their store paths. ldconfig always adds its own
        # glibc's directory, which would list the flake's libc beside
        # Debian's, unless it runs chrooted, here in a copy of the directory
        # at the same path.
        lib=$out/root/usr/lib/x86_64-linux-gnu
        chroot=$(mktemp -d)
        mkdir -p $chroot/etc $chroot$(dirname $lib)
        touch $chroot/etc/ld.so.conf
        cp -a $lib $chroot$lib
        ${pkgs.glibc.bin}/bin/ldconfig -X -r $chroot -C /ld.so.cache $lib
        mv $chroot/ld.so.cache $out/ld.so.cache
        rm -rf $chroot
        ln -s root/usr/bin/node $out/node
        ln -s root/usr/include/node $out/include
        substitute ${pkgs.writeShellScript "enter" ''
          set -euo pipefail
          for target in /lib64/ld-linux-x86-64.so.2 /etc/ld.so.cache /usr/share; do
            if [[ ! -e "$target" ]]; then
              echo "error: $target is missing, so Debian's node has nowhere to be bound" >&2
              exit 1
            fi
          done
          exec ${pkgs.util-linux}/bin/unshare -rm ${pkgs.bash}/bin/bash -euo pipefail -c '
            ${pkgs.util-linux}/bin/mount --bind "$1/root/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2" /lib64/ld-linux-x86-64.so.2
            ${pkgs.util-linux}/bin/mount --bind "$1/ld.so.cache" /etc/ld.so.cache
            ${pkgs.util-linux}/bin/mount --bind "$1/root/usr/share" /usr/share
            ${pkgs.util-linux}/bin/mount -t tmpfs -o mode=1777 tmpfs /tmp
            shift
            exec "$@"
          ' enter "@out@" "$@"
        ''} $out/enter --subst-var out
        chmod +x $out/enter
      '';

      debianNodeDebs = import ./nix/debian-node-debs.nix;
      node26 = nodeOfficial { version = "26.15.1"; hash = "sha256-OC5/iklsJC/PogY9I9eQTLWwYppssFniZUjwR1EeQa4="; };
      nodes = pkgs.linkFarm "node" [
        { name = "26"; path = node26; }
        { name = "24"; path = nodeOfficial { version = "24.22.1"; hash = "sha256-bBcqmrZxj3uAH7WnvUhq8u5eMnWAhqBLhPzOKqdwleY="; }; }
        { name = "22"; path = nodeOfficial { version = "22.23.4"; hash = "sha256-GAW8015oFVWb0uuX20ONP9sOs6XmqXe3wbrcp2M36c4="; }; }
        { name = "nixpkgs-24"; path = nodeNixpkgs "24" pkgs.nodejs_24; }
        { name = "debian-24"; path = nodeDebian { version = "24"; debs = debianNodeDebs; }; }
      ];

      bunOfficial = { version, hash }: pkgs.runCommand "bun-official-${version}" {
        src = pkgs.fetchurl {
          url = "https://github.com/oven-sh/bun/releases/download/bun-v${version}/bun-linux-x64.zip";
          inherit hash;
        };
        nativeBuildInputs = [ pkgs.unzip pkgs.patchelf ];
        dontStrip = true;
        dontPatchELF = true;
        dontFixup = true;
      } ''
        mkdir -p $out/release
        unzip -q $src -d $out/release
        # Bun is non-PIE (ET_EXEC) and links only glibc; changing --set-rpath
        # relocates .dynamic onto a read-only segment in patchelf 0.19, whereas
        # setting only the interpreter lets glibc's loader find its own libs.
        patchelf --set-interpreter ${pkgs.glibc}/lib/ld-linux-x86-64.so.2 $out/release/bun-linux-x64/bun
        $out/release/bun-linux-x64/bun --version
        ln -s release/bun-linux-x64/bun $out/bun
      '';

      buns = pkgs.linkFarm "bun" [
        { name = "1.5.0"; path = bunOfficial { version = "1.5.0"; hash = "sha256-qIJw1DASw90L9B8Zd691OFHDg7F5yImuHbqCLENTO44="; }; }
        { name = "1.4.5"; path = bunOfficial { version = "1.4.5"; hash = "sha256-lFWbO1KJlaSUUvnyQEzsdPLv19BuCgAKjNIUsCw2Zus="; }; }
      ];

      bunWebkitSource = { webkitCommit, srcHash }: pkgs.fetchgit {
        url = "https://github.com/oven-sh/WebKit.git";
        rev = webkitCommit;
        hash = srcHash;
        sparseCheckout = [
          "Source/JavaScriptCore/dfg/*.h"
          "Source/JavaScriptCore/ftl/*.h"
          "Source/JavaScriptCore/jit/*.h"
          "Source/JavaScriptCore/b3/*.h"
        ];
      };

      bunWebkitHeaders = { version, webkitCommit, platform, hash, zigSourceProviderHash, webkitSrc }: pkgs.runCommand "bun-headers-${version}-${platform}" {
        src = pkgs.fetchurl {
          url = "https://github.com/oven-sh/WebKit/releases/download/autobuild-${webkitCommit}/bun-webkit-${platform}.tar.gz";
          inherit hash;
        };
        zigSourceProvider = pkgs.fetchurl {
          url = "https://raw.githubusercontent.com/oven-sh/bun/bun-v${version}/src/jsc/bindings/ZigSourceProvider.h";
          hash = zigSourceProviderHash;
        };
        inherit webkitSrc;
        nativeBuildInputs = [ pkgs.gnutar pkgs.gzip ];
        dontStrip = true;
        dontFixup = true;
      } ''
        mkdir -p $out/webkit-src
        tar xzf $src -C $out --strip-components=1 bun-webkit/include bun-webkit/package.json
        tar xzf $src -C $out --strip-components=1 bun-webkit/compile_commands.json 2>/dev/null || true
        cp -r $webkitSrc/Source $out/webkit-src/Source
        cp $zigSourceProvider $out/ZigSourceProvider.h
      '';

      bunWebkitSrc150 = bunWebkitSource {
        webkitCommit = "98ba5155977261a0fdb17431816ab17b7fff031b";
        srcHash = "sha256-cjGDlPYsZ4jrjlN25HmpvxqV/H6JUgm6AQ3Dfez3ROA=";
      };
      bunWebkitSrc145 = bunWebkitSource {
        webkitCommit = "d6375c72affe0f70222cdcb45012b10f0bf3a9d5";
        srcHash = "sha256-x+Q5o3Z9X8TkYzuAjjXEXQvK68kct7ZaBuRqTe46ODQ=";
      };

      bunHeaders = pkgs.linkFarm "bun-headers" [
        {
          name = "1.5.0-x86_64-linux";
          path = bunWebkitHeaders {
            version = "1.5.0";
            webkitCommit = "98ba5155977261a0fdb17431816ab17b7fff031b";
            platform = "linux-amd64";
            hash = "sha256-0tQAEIQ4ztFzo9JIaMdJzBvAVuyYvmfsO0FLyLXUW6w=";
            zigSourceProviderHash = "sha256-P8Nv5WBaMcyzN/0t+m5LPgl1JfmZJdIlCVev3yoEr3o=";
            webkitSrc = bunWebkitSrc150;
          };
        }
        {
          name = "1.5.0-aarch64-darwin";
          path = bunWebkitHeaders {
            version = "1.5.0";
            webkitCommit = "98ba5155977261a0fdb17431816ab17b7fff031b";
            platform = "macos-arm64";
            hash = "sha256-ji8jRMEkEmmIGu+rOMMIrQr+xnB74+qJvm1iSEa8/n4=";
            zigSourceProviderHash = "sha256-P8Nv5WBaMcyzN/0t+m5LPgl1JfmZJdIlCVev3yoEr3o=";
            webkitSrc = bunWebkitSrc150;
          };
        }
        {
          name = "1.4.5-x86_64-linux";
          path = bunWebkitHeaders {
            version = "1.4.5";
            webkitCommit = "d6375c72affe0f70222cdcb45012b10f0bf3a9d5";
            platform = "linux-amd64";
            hash = "sha256-5qCiO7kdGew50zMe2ZetZ+FWSZUS7jCk4PP9nmTagOo=";
            zigSourceProviderHash = "sha256-L7zFRaYpvOMyNm1UgYDVljhSTr6B1ceabByMJpKpFYk=";
            webkitSrc = bunWebkitSrc145;
          };
        }
        {
          name = "1.4.5-aarch64-darwin";
          path = bunWebkitHeaders {
            version = "1.4.5";
            webkitCommit = "d6375c72affe0f70222cdcb45012b10f0bf3a9d5";
            platform = "macos-arm64";
            hash = "sha256-5cvScg7SAZOEzgoJHJ4Hw4T8T3B2IDO1r3oyBWAWLe0=";
            zigSourceProviderHash = "sha256-L7zFRaYpvOMyNm1UgYDVljhSTr6B1ceabByMJpKpFYk=";
            webkitSrc = bunWebkitSrc145;
          };
        }
      ];

      v8Torque = { version, hash }: pkgs.clangStdenv.mkDerivation {
        pname = "v8-torque";
        inherit version;
        src = pkgs.fetchurl {
          url = "https://nodejs.org/dist/v${version}/node-v${version}.tar.xz";
          inherit hash;
        };
        nativeBuildInputs = [ pkgs.python3 pkgs.gnumake pkgs.which pkgs.cargo pkgs.rustc ];
        dontConfigure = true;
        dontFixup = true;
        buildPhase = ''
          runHook preBuild
          patchShebangs configure tools deps/v8/tools
          ./configure --without-npm 2>&1 | tee configure.log
          if grep -iE 'warning|disabl' configure.log; then
            echo "configure did not configure Node as its release" >&2
            exit 1
          fi
          make -C out BUILDTYPE=Release -j$NIX_BUILD_CORES run_torque
          runHook postBuild
        '';
        installPhase = ''
          runHook preInstall
          mkdir -p $out/torque-generated $out/v8
          for file in class-debug-readers.cc debug-macros.cc bit-fields.h instance-types.h; do
            cp out/Release/obj/gen/torque-generated/$file $out/torque-generated/
          done
          (cd deps/v8 && find include src/objects src/common src/execution src/codegen src/sandbox src/builtins src/debug \
            -maxdepth 1 \( -name '*.h' -o -name '*.tq' \) -exec cp --parents {} $out/v8/ \;)
          # What reading an optimized frame's deoptimization translation
          # needs: its opcodes, its operands' encoding, the flag that would
          # compress it, and how a builtin continuation names its builtin.
          (cd deps/v8 && cp --parents src/deoptimizer/translation-opcode.h src/base/vlq.h \
            src/flags/flag-definitions.h src/utils/utils.h $out/v8/)
          # Bytecodes and their operands, for the sizes that map a Sparkplug
          # frame's instruction to its bytecode when no symbol names V8's table.
          (cd deps/v8 && cp --parents src/interpreter/bytecodes.h \
            src/interpreter/bytecode-operands.h $out/v8/)
          # Where x64's JSEntry saves the frame pointers its caller
          # published, and the root register's bias from the isolate, for
          # reading a running thread's frames from what its isolate says.
          (cd deps/v8 && cp --parents src/execution/x64/frame-constants-x64.h \
            src/codegen/x64/constants-x64.h $out/v8/)
          cp deps/v8/include/v8-version.h $out/v8/
          runHook postInstall
        '';
      };
      v8Torques = pkgs.linkFarm "v8-torque" [
        { name = "14.6"; path = v8Torque { version = "26.15.1"; hash = "sha256-2MVkA//vtlQDNVQesDJho7sQetpvT1eYs5iQ81VW4fc="; }; }
        { name = "13.6"; path = v8Torque { version = "24.22.1"; hash = "sha256-T1N5eWKAza6wwvNY/QS2oWzE+336g7WoyRqdljtDUjE="; }; }
        { name = "12.4"; path = v8Torque { version = "22.23.4"; hash = "sha256-e5rcgtYS0KKoY9lsRt4iklUuJQzuUZVuu+AUbEKqyuk="; }; }
      ];

      gfortran = pkgs.writeShellScriptBin "gfortran" ''
        exec ${pkgs.gfortran15}/bin/gfortran "$@"
      '';

      ldc2 = pkgs.writeShellScriptBin "ldc2" ''
        exec ${pkgs.ldc}/bin/ldc2 "$@"
      '';

      gnatmake = pkgs.writeShellScriptBin "gnatmake" ''
        PATH=${pkgs.gnat15}/bin:$PATH exec gnatmake "$@"
      '';

      # Pre-built exotic DWARF gallery fixtures (Odin, Fortran, D, Nim, Ada) so
      # `devShells.default` avoids shipping ~3 GiB of compilers while preserving
      # full runtime execution and DWARF coverage in `gallery.rs` / `views.rs`.
      galleryFixturesSrc = pkgs.lib.fileset.toSource {
        root = ./tests/fixtures;
        fileset = pkgs.lib.fileset.unions [
          ./tests/fixtures/odin
          ./tests/fixtures/fortran
          ./tests/fixtures/d
          ./tests/fixtures/nim
          ./tests/fixtures/ada
        ];
      };
      galleryFixtures = pkgs.runCommand "microscope-gallery-fixtures" {
        src = galleryFixturesSrc;
        nativeBuildInputs = [
          pkgs.gcc
          pkgs.clang
          pkgs.odin
          gfortran
          ldc2
          pkgs.nim
          gnatmake
          pkgs.nukeReferences
          pkgs.removeReferencesTo
        ];
        hardeningDisable = [ "all" ];
        dontStrip = true;
        # Keep only actual runtime shared libraries; strip build-time compiler
        # store paths embedded in DWARF `.debug_str` so the closure stays ~70 MiB
        # instead of pulling in 4.8 GiB of compilers.
        allowedReferences = [
          pkgs.glibc
          pkgs.gcc-unwrapped.lib
          pkgs.gcc-unwrapped.libgcc
          pkgs.gfortran15.cc.lib
        ];
      } ''
        build=$(mktemp -d)
        export HOME="$build/home" XDG_CACHE_HOME="$build/cache"
        mkdir -p "$HOME" "$XDG_CACHE_HOME" "$out"
        unset NIX_CFLAGS_COMPILE NIX_CFLAGS_COMPILE_FOR_BUILD

        odin build "$src/odin/values.odin" -file -debug -vet -strict-style -o:none -out:"$out/values-odin-o0"
        odin build "$src/odin/values.odin" -file -debug -vet -strict-style -o:speed -out:"$out/values-odin-o2"
        odin build "$src/odin/containers.odin" -file -debug -vet -strict-style -o:none -out:"$out/containers-odin-o0"
        odin build "$src/odin/containers.odin" -file -debug -vet -strict-style -o:speed -out:"$out/containers-odin-o2"

        odin build "$src/odin/library.odin" -file -debug -vet -strict-style -o:none -out:"$out/library-odin-o0"
        odin build "$src/odin/library.odin" -file -debug -vet -strict-style -o:speed -out:"$out/library-odin-o2"

        mkdir -p "$build/f0" "$build/f2"
        gfortran -g -Wall -Werror -Wno-maybe-uninitialized -J "$build/f0" -O0 -o "$out/values-fortran-o0" "$src/fortran/values.f90"
        gfortran -g -Wall -Werror -Wno-maybe-uninitialized -J "$build/f2" -O2 -o "$out/values-fortran-o2" "$src/fortran/values.f90"

        ldc2 -g -w -O0 "-od=$build/d0" "-of=$out/values-d-o0" "$src/d/values.d"
        ldc2 -g -w -O0 "-od=$build/dc0" "-of=$out/containers-d-o0" "$src/d/containers.d"
        ldc2 -g -w -O2 "-od=$build/dc2" "-of=$out/containers-d-o2" "$src/d/containers.d"

        ldc2 -g -w -O0 "-od=$build/dl0" "-of=$out/library-d-o0" "$src/d/library.d"
        ldc2 -g -w -O2 "-od=$build/dl2" "-of=$out/library-d-o2" "$src/d/library.d"

        nim c --skipUserCfg --skipParentCfg --hints:off --warningAsError:on --debugger:native \
          --cc:gcc --opt:none "--nimcache:$build/nim0" "--out:$out/values-nim-gcc-o0" "$src/nim/values.nim"
        nim c --skipUserCfg --skipParentCfg --hints:off --warningAsError:on --debugger:native \
          --cc:clang --opt:speed "--nimcache:$build/nim2" "--out:$out/values-nim-clang-o2" "$src/nim/values.nim"

        nim c --skipUserCfg --skipParentCfg --hints:off --warningAsError:on --debugger:native \
          --cc:gcc --opt:none "--nimcache:$build/niml0" "--out:$out/library-nim-gcc-o0" "$src/nim/library.nim"
        nim c --skipUserCfg --skipParentCfg --hints:off --warningAsError:on --debugger:native \
          --cc:clang --opt:speed "--nimcache:$build/niml2" "--out:$out/library-nim-clang-o2" "$src/nim/library.nim"

        mkdir -p "$build/ada0" "$build/ada2" "$build/adal0" "$build/adal2"
        (cd "$build/ada0" && gnatmake -q -g -gnat2022 -gnatwa -gnatwe -O0 -o "$out/values-ada-o0" "$src/ada/values.adb")
        (cd "$build/ada2" && gnatmake -q -g -gnat2022 -gnatwa -gnatwe -O2 -o "$out/values-ada-o2" "$src/ada/values.adb")

        (cd "$build/adal0" && gnatmake -q -g -gnat2022 -gnatwa -gnatwe -O0 -o "$out/library-ada-o0" "$src/ada/library.adb")
        (cd "$build/adal2" && gnatmake -q -g -gnat2022 -gnatwa -gnatwe -O2 -o "$out/library-ada-o2" "$src/ada/library.adb")

        nuke-refs \
          -e "${pkgs.glibc}" \
          -e "${pkgs.gcc-unwrapped.lib}" \
          -e "${pkgs.gcc-unwrapped.libgcc}" \
          -e "${pkgs.gfortran15.cc.lib}" \
          "$out"/*
        remove-references-to -t "$src" -t "${pkgs.ldc.include}" "$out"/*
      '';

      tokioFixtureCrates = lockFiles: pkgs.symlinkJoin {
        name = "tokio-fixture-crates";
        paths = map (lockFile: pkgs.rustPlatform.importCargoLock { inherit lockFile; }) lockFiles;
      };

      benchCorpus = pkgs.runCommand "microscope-bench-corpus" {
        src = ./bench/corpus;
        nativeBuildInputs = [ pkgs.gcc rust goStable zig pkgs.nukeReferences ];
        hardeningDisable = [ "all" ];
        dontStrip = true;
        dontFixup = true;
        # Corpus binaries are loaded statically for DWARF/ELF benchmarks, never executed.
        # Nuking store references keeps the closure at ~16 MiB instead of ~3.25 GiB and
        # prevents toolchain store-hash changes from altering corpus SHA-256 digests.
        allowedReferences = [ ];
      } ''
        build=$(mktemp -d)
        # Zig has no debug-path remapping; compile from the immutable source.
        cd "$src"
        export HOME="$build/home" XDG_CACHE_HOME="$build/cache"
        mkdir -p "$HOME" "$XDG_CACHE_HOME"
        export SOURCE_DATE_EPOCH=1
        # The stdenv seed and RPATH name $out; neither belongs in corpus bytes.
        export NIX_CFLAGS_COMPILE="-frandom-seed=microscope-bench-corpus"
        export NIX_LDFLAGS=""

        g++ main.cpp -o "$build/cpp" -std=c++20 -O0 -g -gdwarf-5 \
          -march=x86-64 -mtune=generic \
          -ffile-prefix-map="$PWD"=/microscope/bench/corpus
        rustc main.rs -o "$build/rust" --edition=2024 --crate-name bench_corpus \
          --target=x86_64-unknown-linux-gnu -C target-cpu=x86-64 \
          -C opt-level=0 -C debuginfo=2 -C codegen-units=1 \
          --remap-path-prefix="$PWD"=/microscope/bench/corpus

        export GOENV=off GOTOOLCHAIN=local GOPROXY=off GOSUMDB=off
        export GOOS=linux GOARCH=amd64 GOAMD64=v1 CGO_ENABLED=0 GOMAXPROCS=1
        export GOPATH="$build/go-path" GOCACHE="$build/go-cache" GOMODCACHE="$build/go-mod-cache"
        go build -trimpath -buildvcs=false -gcflags='all=-N -l' \
          -ldflags=-buildid= -o "$build/go" main.go

        # FD paths keep compiler-rt's DWARF stable without sharing its caches.
        mkdir "$build/zig-cache" "$build/zig-global-cache"
        exec 3<"$build/zig-cache" 4<"$build/zig-global-cache"
        zig build-exe main.zig -femit-bin="$build/zig" -target x86_64-linux-gnu \
          -mcpu=baseline -O Debug -fno-llvm -fno-strip -j1 \
          --cache-dir /proc/self/fd/3 --global-cache-dir /proc/self/fd/4

        mkdir "$out"
        install -m755 "$build/"{cpp,rust,go,zig} "$out/"
        nuke-refs "$out/"{cpp,rust,go,zig}
      '';

      coreEnv = {
        NIX_HARDENING_ENABLE = "";
        SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        NIX_SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        DUCKDB_LIB_DIR = "${duckdbGlibc.lib}/lib";
        DUCKDB_INCLUDE_DIR = "${duckdbGlibc.dev}/include";
        RUSTFLAGS = "-C link-arg=-fuse-ld=mold -C link-arg=-Wl,--dynamic-linker=${pkgs.glibc}/lib/ld-linux-x86-64.so.2 -C link-arg=-Wl,-rpath,${duckdbGlibc.lib}/lib";
        MICROSCOPE_BPF_CLANG = "${pkgs.llvmPackages.clang-unwrapped}/bin/clang";
        MICROSCOPE_BPF_INCLUDE = "${pkgs.libbpf}/include:${pkgs.linuxHeaders}/include";
        MICROSCOPE_SDK_CHECKS = "1";
        MICROSCOPE_ADVISORY_DB = "${advisory-db}";
        MICROSCOPE_ADVISORY_DB_DATE = toString advisory-db.lastModified;
        MICROSCOPE_LIBGHOSTTY_VT = "${pkgs.libghostty-vt}/lib/libghostty-vt.so";
      };

      corePackages = with pkgs; [
        rust
        cargo-nextest
        cargo-deny
        cargo-vet
        just
        gcc
        mold
        llvmPackages.bintools
        libghostty-vt
        systemd
        git
        jq
        pkg-config
        util-linux
        nodejs_24
        pnpm_12
      ];

      # Lean shell for Amp hosted cloud orbs and fast `just check` loops (~2.5 GiB).
      core = pkgs.mkShell (coreEnv // {
        packages = corePackages;
      });

      # Web-focused shell: lean core + Chromium-only Playwright for browser component/e2e tests.
      chromiumOnly = pkgs.playwright-driver.browsers.override {
        withFirefox = false;
        withWebkit = false;
        withFfmpeg = false;
      };
      web = pkgs.mkShell (coreEnv // {
        PLAYWRIGHT_BROWSERS_PATH = "${chromiumOnly}";
        PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS = "true";
        PLAYWRIGHT_DRIVER_VERSION = pkgs.playwright-driver.version;
        packages = corePackages;
      });

      # On-demand multi-compiler shell for DWARF / unwind conformance testing across
      # GCC 13–16 and Clang 18, 20–22 without bloating `default` or `core`.
      versionedCompiler = name: bin: pkgs.writeShellScriptBin name ''
        unset NIX_CFLAGS_COMPILE NIX_LDFLAGS
        exec ${bin} "$@"
      '';
      compilerMatrix = pkgs.mkShell (coreEnv // {
        MICROSCOPE_COMPILER_MATRIX = "gcc-13,gcc-14,gcc-15,gcc-16,clang-18,clang-20,clang-21,clang-22";
        packages = corePackages ++ [
          pkgs.dwz
          (versionedCompiler "gcc-13" "${pkgs.gcc13}/bin/gcc")
          (versionedCompiler "g++-13" "${pkgs.gcc13}/bin/g++")
          (versionedCompiler "gcc-14" "${pkgs.gcc14}/bin/gcc")
          (versionedCompiler "g++-14" "${pkgs.gcc14}/bin/g++")
          (versionedCompiler "gcc-15" "${pkgs.gcc15}/bin/gcc")
          (versionedCompiler "g++-15" "${pkgs.gcc15}/bin/g++")
          (versionedCompiler "gcc-16" "${pkgs.gcc16}/bin/gcc")
          (versionedCompiler "g++-16" "${pkgs.gcc16}/bin/g++")
          (versionedCompiler "clang-18" "${pkgs.llvmPackages_18.clang}/bin/clang")
          (versionedCompiler "clang++-18" "${pkgs.llvmPackages_18.clang}/bin/clang++")
          (versionedCompiler "clang-20" "${pkgs.llvmPackages_20.clang}/bin/clang")
          (versionedCompiler "clang++-20" "${pkgs.llvmPackages_20.clang}/bin/clang++")
          (versionedCompiler "clang-21" "${pkgs.llvmPackages_21.clang}/bin/clang")
          (versionedCompiler "clang++-21" "${pkgs.llvmPackages_21.clang}/bin/clang++")
          (versionedCompiler "clang-22" "${pkgs.llvmPackages_22.clang}/bin/clang")
          (versionedCompiler "clang++-22" "${pkgs.llvmPackages_22.clang}/bin/clang++")
        ];
      });

      default = pkgs.mkShell (coreEnv // {
        MICROSCOPE_BENCH_CORPUS = "${benchCorpus}";
        MICROSCOPE_GALLERY_FIXTURES = "${galleryFixtures}";
        MICROSCOPE_ZIG_VERSION = zigVersion;

        GLIBC_STATIC_LIBRARIES = "${pkgs.glibc.static}/lib";

        GLIBC_LIBRARIES = "${pkgs.glibc}/lib";

        MICROSCOPE_UBUNTU_GLIBC = "${ubuntuGlibcs}";

        MICROSCOPE_CPYTHON = "${cpython}";

        MICROSCOPE_NODE = "${nodes}";

        MICROSCOPE_BUN = "${buns}";
        MICROSCOPE_BUN_HEADERS = "${bunHeaders}";

        MICROSCOPE_TSX = "${pkgs.tsx}/lib/tsx";
        MICROSCOPE_ESBUILD = "${pkgs.esbuild}/bin/esbuild";

        MICROSCOPE_V8_TORQUE = "${v8Torques}";

        MICROSCOPE_GO_NEXT = "${goNext}/bin/go";

        MICROSCOPE_FIXTURE_CRATES = tokioFixtureCrates [
          ./tests/fixtures/rust/tokio/Cargo.lock
          ./tests/fixtures/rust/tokio/tokio-1.51/Cargo.lock
          ./tests/fixtures/rust/tokio/tokio-1.53/Cargo.lock
        ];

        PLAYWRIGHT_BROWSERS_PATH = "${chromiumOnly}";
        PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS = "true";
        PLAYWRIGHT_DRIVER_VERSION = pkgs.playwright-driver.version;
        FONTCONFIG_FILE = pkgs.writeText "fonts.conf" ''
          <?xml version="1.0"?>
          <!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
          <fontconfig>
            <dir>${pkgs.ibm-plex.override { families = [ "sans" ]; }}</dir>
            <dir>${pkgs.jetbrains-mono}</dir>
            <cachedir prefix="xdg">fontconfig</cachedir>
            <alias><family>sans-serif</family><prefer><family>IBM Plex Sans</family></prefer></alias>
            <alias><family>monospace</family><prefer><family>JetBrains Mono</family></prefer></alias>
          </fontconfig>
        '';

        MICROSCOPE_DUCKDB_STATIC_LIB_DIR = "${duckdbStaticMusl.lib}/lib";
        MICROSCOPE_DUCKDB_STATIC_INCLUDE_DIR = "${duckdbStaticMusl.dev}/include";

        CC_x86_64_unknown_linux_musl = "${pkgsStatic.stdenv.cc}/bin/x86_64-unknown-linux-musl-gcc";
        AR_x86_64_unknown_linux_musl = "${pkgsStatic.stdenv.cc.bintools}/bin/x86_64-unknown-linux-musl-ar";
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "${pkgsStatic.stdenv.cc}/bin/x86_64-unknown-linux-musl-gcc";
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS = "-C target-feature=+crt-static -C link-self-contained=no -C link-arg=-fuse-ld=mold -L ${muslPicGccCc.lib}/x86_64-unknown-linux-musl/lib -L ${pkgsStatic.llvmPackages.libunwind}/lib";
        MICROSCOPE_MUSL_VERSION = pkgsStatic.musl.version;

        packages = corePackages ++ (with pkgs; [
          cargo-fuzz
          cargo-mutants
          cargo-auditable
          cargo-audit
          clang
          clangLibcxx
          muslGcc
          muslClang

          patchelf
          gdb
          lldb

          dwz

          strace

          perf
          valgrind
          goStable
          python3
          (writeShellScriptBin "otel-fixture-python" ''
            exec ${python3.withPackages (p: [ p.opentelemetry-sdk p.opentelemetry-exporter-otlp-proto-http ])}/bin/python3 "$@"
          '')
          kind
          kubectl
          zig
          xvfb
        ]);
      });
      microscopeCargoLock = {
        lockFile = ./Cargo.lock;
        outputHashes = {
          "cpp_demangle-0.5.1" = "sha256-xXWMLkXYxTP8//e1sOCwOV1GWZMMHLYCZQ+KlCFb13o=";
        };
      };
      mkWebAssets = { targetPkgs, targetRust, targetRustPlatform, cargoDeps, pnpmDepsHash }:
        let
          wasm = targetPkgs.stdenv.mkDerivation {
            pname = "microscope-wasm";
            version = "0.1.0";
            src = targetPkgs.lib.fileset.toSource {
              root = ./.;
              fileset = targetPkgs.lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./README.md
                ./src
                ./crates
                ./sdk/rust-probes
                ./sdk/rust-visualizer
                ./views/visualizers-wasm
              ];
            };
            inherit cargoDeps;
            NIX_HARDENING_ENABLE = "";
            nativeBuildInputs = [
              targetRustPlatform.cargoSetupHook
              targetRust
            ];
            buildPhase = ''
              runHook preBuild
              cargo build --offline --locked -p microscope-wasm \
                --target wasm32-unknown-unknown --profile wasm \
                -j "$NIX_BUILD_CORES"
              cargo build --offline --locked -p microscope-visual-wasm \
                --target wasm32-unknown-unknown --profile wasm \
                -j "$NIX_BUILD_CORES"
              cargo build --offline --locked --manifest-path views/visualizers-wasm/Cargo.toml \
                --target wasm32-unknown-unknown --release \
                -j "$NIX_BUILD_CORES"
              runHook postBuild
            '';
            installPhase = ''
              runHook preInstall
              install -Dm644 target/wasm32-unknown-unknown/wasm/microscope_wasm.wasm \
                "$out/microscope.wasm"
              install -Dm644 target/wasm32-unknown-unknown/wasm/microscope_visual_wasm.wasm \
                "$out/visual-host.wasm"
              install -Dm644 views/visualizers-wasm/target/wasm32-unknown-unknown/release/microscope_builtins_wasm.wasm \
                "$out/visualizers.wasm"
              runHook postInstall
            '';
          };
          pnpmDeps = targetPkgs.fetchPnpmDeps {
            pname = "microscope-web";
            version = "0.1.0";
            src = targetPkgs.lib.fileset.toSource {
              root = ./web;
              fileset = targetPkgs.lib.fileset.unions [
                ./web/package.json
                ./web/pnpm-lock.yaml
              ];
            };
            pnpm = targetPkgs.pnpm_12;
            fetcherVersion = 4;
            hash = pnpmDepsHash;
          };
        in
        targetPkgs.stdenvNoCC.mkDerivation {
          pname = "microscope-web";
          version = "0.1.0";
          src = targetPkgs.lib.cleanSourceWith {
            src = ./web;
            filter = path: _type:
              let base = baseNameOf (toString path);
              in base != "node_modules" && base != "generated";
          };
          inherit pnpmDeps;
          nativeBuildInputs = [
            targetPkgs.nodejs_24
            targetPkgs.pnpm_12
            targetPkgs.pnpmConfigHook
          ];
          buildPhase = ''
            runHook preBuild
            mkdir -p generated
            cp ${wasm}/microscope.wasm generated/microscope.wasm
            cp ${wasm}/visual-host.wasm generated/visual-host.wasm
            cp ${wasm}/visualizers.wasm generated/visualizers.wasm
            ./node_modules/.bin/vite build --logLevel warn --outDir ../build/web --emptyOutDir
            node bundle-size.ts
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            cp -r ../build/web "$out"
            runHook postInstall
          '';
        };
      linuxRustPlatform = pkgs.makeRustPlatform {
        cargo = rust;
        rustc = rust;
      };
      linuxCargoDeps = linuxRustPlatform.importCargoLock microscopeCargoLock;
      linuxWebAssets = mkWebAssets {
        targetPkgs = pkgs;
        targetRust = rust;
        targetRustPlatform = linuxRustPlatform;
        cargoDeps = linuxCargoDeps;
        pnpmDepsHash = "sha256-oLOULEMONgKKDzMGQfMiTqX2BK0U9IYY3Jj4x6lQXs4=";
      };
      linuxMicroscope = linuxRustPlatform.buildRustPackage {
        pname = "microscope";
        version = "0.1.0";
        src = pkgs.lib.cleanSource self;
        cargoDeps = linuxCargoDeps;
        cargoBuildFlags = [ "--bin" "microscope" ];
        doCheck = false;
        NIX_HARDENING_ENABLE = "";
        DUCKDB_LIB_DIR = "${duckdbGlibc.lib}/lib";
        DUCKDB_INCLUDE_DIR = "${duckdbGlibc.dev}/include";
        MICROSCOPE_BPF_CLANG = "${pkgs.llvmPackages.clang-unwrapped}/bin/clang";
        MICROSCOPE_BPF_INCLUDE = "${pkgs.libbpf}/include:${pkgs.linuxHeaders}/include";
        buildInputs = [ duckdbGlibc ];
        preBuild = ''
          rm -rf build/web
          mkdir -p build
          cp -rL ${linuxWebAssets} build/web
        '';
        meta.mainProgram = "microscope";
      };
      darwinSystem = "aarch64-darwin";
      darwinPkgs = import nixpkgs {
        system = darwinSystem;
        overlays = [ rust-overlay.overlays.default ];
      };
      darwinRust = mkRust darwinPkgs [ "wasm32-unknown-unknown" ];
      darwinCargoNextest = mkCargoNextest darwinPkgs;
      darwinGoStable = mkGoStable darwinPkgs;
      darwinZig = mkZig darwinSystem;
      darwinDuckdb = duckdbRelease darwinPkgs darwinPkgs.duckdb;
      darwinDuckdbStaticExtConfig = darwinPkgs.writeText "microscope-duckdb-extensions.cmake" ''
        duckdb_extension_load(core_functions)
        duckdb_extension_load(json)
      '';
      darwinDuckdbStatic = (duckdbRelease darwinPkgs darwinPkgs.duckdb).overrideAttrs (old: {
        pname = "duckdb-static-darwin";
        doInstallCheck = false;
        buildInputs = [ ];
        nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [
          darwinPkgs.llvmPackages.bintools-unwrapped
        ];
        cmakeFlags = [
          "-DBUILD_SHARED_LIBS=OFF"
          "-DBUILD_SHELL=OFF"
          "-DBUILD_UNITTESTS=OFF"
          "-DBUILD_ODBC_DRIVER=FALSE"
          "-DJDBC_DRIVER=FALSE"
          "-DENABLE_EXTENSION_LOAD=OFF"
          "-DENABLE_BUILTIN_HTTPLIB=OFF"
          "-DENABLE_JEMALLOC=OFF"
          "-DDUCKDB_EXTENSION_CONFIGS=${darwinDuckdbStaticExtConfig}"
          "-DSKIP_EXTENSIONS=parquet;icu;autocomplete;tpch;tpcds"
          "-DCMAKE_POSITION_INDEPENDENT_CODE=ON"
          "-DCMAKE_C_FLAGS=-fPIC"
          "-DCMAKE_CXX_FLAGS=-fPIC"
          "-DOVERRIDE_GIT_DESCRIBE=v${old.version}-0-g${old.rev}"
        ];
        ninjaFlags = [
          "duckdb_static"
          "core_functions_extension"
          "json_extension"
        ];
        installPhase = ''
          runHook preInstall
          mkdir -p "$out" "$lib/lib" "$dev/include"
          cp -r ../src/include/duckdb.h ../src/include/duckdb.hpp ../src/include/duckdb "$dev/include/"
          mapfile -t archives < <(find . -name 'lib*.a' | sort)
          llvm-libtool-darwin -static -o "$lib/lib/libduckdb_static.a" "''${archives[@]}"
          # Registers the extensions before main. Nothing refers to it, so it is linked whole.
          sed -e 's/@LINK_EXTENSION_LIST@/core_functions json/' \
            -e 's/@DESCRIBE_DECLARATIONS@/int32_t duckdb_extension_core_functions_describe(duckdb_extension_descriptor *); int32_t duckdb_extension_json_describe(duckdb_extension_descriptor *);/' \
            -e 's/@DESCRIBE_REGISTRATIONS@/result |= duckdb_register_static_extension(duckdb_extension_core_functions_describe); result |= duckdb_register_static_extension(duckdb_extension_json_describe);/' \
            ../extension/loader/static_extension_loader.c.in > loader.c
          "$CC" -fPIC -DDUCKDB_STATIC_BUILD -I../src/include -c loader.c -o loader.o
          "$CXX" -std=c++17 -fPIC -DDUCKDB_STATIC_BUILD -I../src/include -c ../extension/loader/static_extension_autoregister.cpp -o autoregister.o
          llvm-libtool-darwin -static -o "$lib/lib/libduckdb_static_extension_loader.a" loader.o autoregister.o
          runHook postInstall
        '';
      });
      darwinDebuggerEntitlements = darwinPkgs.writeText "microscope-debugger-entitlements.plist" ''
        <?xml version="1.0" encoding="UTF-8"?>
        <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
        <plist version="1.0">
        <dict>
            <key>com.apple.security.cs.debugger</key>
            <true/>
        </dict>
        </plist>
      '';
      darwinRustPlatform = darwinPkgs.makeRustPlatform {
        cargo = darwinRust;
        rustc = darwinRust;
      };
      darwinCargoDeps = darwinRustPlatform.importCargoLock microscopeCargoLock;
      darwinWebAssets = mkWebAssets {
        targetPkgs = darwinPkgs;
        targetRust = darwinRust;
        targetRustPlatform = darwinRustPlatform;
        cargoDeps = darwinCargoDeps;
        pnpmDepsHash = "sha256-3Rc/holNVvmJxDZazhjSpcft4fEhjFc7vh2O1b8qDKQ=";
      };
      darwinMicroscope = darwinRustPlatform.buildRustPackage {
        pname = "microscope";
        version = "0.1.0";
        src = darwinPkgs.lib.cleanSource self;
        cargoDeps = darwinCargoDeps;
        cargoBuildFlags = [ "--bin" "microscope" ];
        doCheck = false;
        MACOSX_DEPLOYMENT_TARGET = "14.0";
        NIX_HARDENING_ENABLE = "";
        DUCKDB_STATIC = "1";
        DUCKDB_LIB_DIR = "${darwinDuckdbStatic.lib}/lib";
        DUCKDB_INCLUDE_DIR = "${darwinDuckdbStatic.dev}/include";
        nativeBuildInputs = [
          darwinPkgs.clang
          darwinPkgs.llvmPackages.bintools-unwrapped
          darwinPkgs.rcodesign
        ];
        preBuild = ''
          rm -rf build/web
          mkdir -p build
          cp -rL ${darwinWebAssets} build/web
        '';
        postFixup = ''
          bash ./scripts/finalize-macos-binary.sh \
            --sandbox-entitlements "${darwinDebuggerEntitlements}" \
            "$out/bin/microscope"
        '';
        meta.mainProgram = "microscope";
      };

      darwinCoreEnv = {
        MACOSX_DEPLOYMENT_TARGET = "14.0";
        NIX_HARDENING_ENABLE = "";
        SSL_CERT_FILE = "${darwinPkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        NIX_SSL_CERT_FILE = "${darwinPkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        DUCKDB_LIB_DIR = "${darwinDuckdb.lib}/lib";
        DUCKDB_INCLUDE_DIR = "${darwinDuckdb.dev}/include";
        MICROSCOPE_DUCKDB_STATIC_LIB_DIR = "${darwinDuckdbStatic.lib}/lib";
        MICROSCOPE_DUCKDB_STATIC_INCLUDE_DIR = "${darwinDuckdbStatic.dev}/include";
        MICROSCOPE_ADVISORY_DB = "${advisory-db}";
        MICROSCOPE_ADVISORY_DB_DATE = toString advisory-db.lastModified;
        MICROSCOPE_LIBGHOSTTY_VT = "${darwinPkgs.libghostty-vt}/lib/libghostty-vt.dylib";
      };

      darwinCorePackages = with darwinPkgs; [
        bashInteractive
        coreutils
        llvmPackages.bintools
        rcodesign
        darwinRust
        darwinCargoNextest
        cargo-deny
        cargo-vet
        just
        clang
        git
        jq
        pkg-config
        nodejs_24
        pnpm_12
        python3
        darwinDuckdb
        libghostty-vt
      ];

      darwinCore = darwinPkgs.mkShell (darwinCoreEnv // {
        packages = darwinCorePackages;
      });

      darwinChromiumOnly = darwinPkgs.playwright-driver.browsers.override {
        withFirefox = false;
        withWebkit = false;
        withFfmpeg = false;
      };

      darwinWebEnv = {
        PLAYWRIGHT_BROWSERS_PATH = "${darwinChromiumOnly}";
        PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS = "true";
        PLAYWRIGHT_DRIVER_VERSION = darwinPkgs.playwright-driver.version;
      };

      darwinWeb = darwinPkgs.mkShell (darwinCoreEnv // darwinWebEnv // {
        packages = darwinCorePackages;
      });

      darwinBunOfficial = { version, hash }: darwinPkgs.runCommand "bun-official-${version}" {
        src = darwinPkgs.fetchurl {
          url = "https://github.com/oven-sh/bun/releases/download/bun-v${version}/bun-darwin-aarch64.zip";
          inherit hash;
        };
        nativeBuildInputs = [ darwinPkgs.unzip ];
        dontStrip = true;
        dontFixup = true;
      } ''
        mkdir -p $out/release
        unzip -q $src -d $out/release
        chmod +x $out/release/bun-darwin-aarch64/bun
        ln -s release/bun-darwin-aarch64/bun $out/bun
      '';

      darwinBuns = darwinPkgs.linkFarm "bun" [
        { name = "1.5.0"; path = darwinBunOfficial { version = "1.5.0"; hash = "sha256-8ZTCyXwYzzseVbW+hrzG8x2PthThltomaYbfRAJ+bmc="; }; }
        { name = "1.4.5"; path = darwinBunOfficial { version = "1.4.5"; hash = "sha256-tda8LhPK8U5XyJZh6J79Bz/xYWW0G/5DiCYWQQYJzRA="; }; }
      ];

      darwinBunWebkitSource = { webkitCommit, srcHash }: darwinPkgs.fetchgit {
        url = "https://github.com/oven-sh/WebKit.git";
        rev = webkitCommit;
        hash = srcHash;
        sparseCheckout = [
          "Source/JavaScriptCore/dfg/*.h"
          "Source/JavaScriptCore/ftl/*.h"
          "Source/JavaScriptCore/jit/*.h"
          "Source/JavaScriptCore/b3/*.h"
        ];
      };

      darwinBunWebkitHeaders = { version, webkitCommit, hash, zigSourceProviderHash, webkitSrc }: darwinPkgs.runCommand "bun-headers-${version}-macos-arm64" {
        src = darwinPkgs.fetchurl {
          url = "https://github.com/oven-sh/WebKit/releases/download/autobuild-${webkitCommit}/bun-webkit-macos-arm64.tar.gz";
          inherit hash;
        };
        zigSourceProvider = darwinPkgs.fetchurl {
          url = "https://raw.githubusercontent.com/oven-sh/bun/bun-v${version}/src/jsc/bindings/ZigSourceProvider.h";
          hash = zigSourceProviderHash;
        };
        inherit webkitSrc;
        nativeBuildInputs = [ darwinPkgs.gnutar darwinPkgs.gzip ];
        dontStrip = true;
        dontFixup = true;
      } ''
        mkdir -p $out/webkit-src
        tar xzf $src -C $out --strip-components=1 bun-webkit/include bun-webkit/package.json
        tar xzf $src -C $out --strip-components=1 bun-webkit/compile_commands.json 2>/dev/null || true
        cp -r $webkitSrc/Source $out/webkit-src/Source
        cp $zigSourceProvider $out/ZigSourceProvider.h
      '';

      darwinBunHeaders = darwinPkgs.linkFarm "bun-headers" [
        {
          name = "1.5.0-aarch64-darwin";
          path = darwinBunWebkitHeaders {
            version = "1.5.0";
            webkitCommit = "98ba5155977261a0fdb17431816ab17b7fff031b";
            hash = "sha256-ji8jRMEkEmmIGu+rOMMIrQr+xnB74+qJvm1iSEa8/n4=";
            zigSourceProviderHash = "sha256-P8Nv5WBaMcyzN/0t+m5LPgl1JfmZJdIlCVev3yoEr3o=";
            webkitSrc = darwinBunWebkitSource {
              webkitCommit = "98ba5155977261a0fdb17431816ab17b7fff031b";
              srcHash = "sha256-cjGDlPYsZ4jrjlN25HmpvxqV/H6JUgm6AQ3Dfez3ROA=";
            };
          };
        }
        {
          name = "1.4.5-aarch64-darwin";
          path = darwinBunWebkitHeaders {
            version = "1.4.5";
            webkitCommit = "d6375c72affe0f70222cdcb45012b10f0bf3a9d5";
            hash = "sha256-5cvScg7SAZOEzgoJHJ4Hw4T8T3B2IDO1r3oyBWAWLe0=";
            zigSourceProviderHash = "sha256-L7zFRaYpvOMyNm1UgYDVljhSTr6B1ceabByMJpKpFYk=";
            webkitSrc = darwinBunWebkitSource {
              webkitCommit = "d6375c72affe0f70222cdcb45012b10f0bf3a9d5";
              srcHash = "sha256-x+Q5o3Z9X8TkYzuAjjXEXQvK68kct7ZaBuRqTe46ODQ=";
            };
          };
        }
      ];

      darwinDefault = darwinPkgs.mkShell (darwinCoreEnv // darwinWebEnv // {
        MICROSCOPE_ZIG_VERSION = zigVersion;
        MICROSCOPE_BUN = "${darwinBuns}";
        MICROSCOPE_BUN_HEADERS = "${darwinBunHeaders}";
        packages = darwinCorePackages ++ [
          darwinGoStable
          darwinZig
        ];
      });
    in {
      packages.${system} = {
        default = linuxMicroscope;
        microscope = linuxMicroscope;
        bench-corpus = benchCorpus;
        gallery-fixtures = galleryFixtures;
        libduckdb-glibc = duckdbGlibc;
        libduckdb-static-musl = duckdbStaticMusl;
        musl-pic-libstdcxx = muslPicGccCc.lib;
      };

      packages.${darwinSystem} = {
        default = darwinMicroscope;
        microscope = darwinMicroscope;
        libduckdb-static = darwinDuckdbStatic;
      };

      devShells.${system} = {
        inherit default core web;
        full = default;
        "compiler-matrix" = compilerMatrix;

        # The oldest and the newest Rust and Tokio that docs/languages.md promises.
        "rust-matrix" = default.overrideAttrs {
          MICROSCOPE_RUST_MATRIX = [
            pkgs.rust-bin.stable."1.85.1".minimal
            pkgs.rust-bin.stable.latest.minimal
          ];
          MICROSCOPE_TOKIO_RELEASES = "1.38 1.55";
          MICROSCOPE_FIXTURE_CRATES = tokioFixtureCrates [
            ./tests/fixtures/rust/tokio/Cargo.lock
            ./tests/fixtures/rust/tokio/tokio-1.38/Cargo.lock
            ./tests/fixtures/rust/tokio/tokio-1.55/Cargo.lock
          ];
        };

        profile = default.overrideAttrs (previous: {
          nativeBuildInputs = previous.nativeBuildInputs ++ (with pkgs; [
            samply
            hotspot
            heaptrack
            hyperfine
            poop
            kdePackages.kcachegrind
          ]);
        });
      };

      devShells.${darwinSystem} = {
        default = darwinDefault;
        core = darwinCore;
        web = darwinWeb;
        full = darwinDefault;
      };

      nixosModules.microscope-bpf = { pkgs, ... }: {
        security.wrappers.microscope-bpf = {
          source = "${pkgs.coreutils}/bin/env";
          owner = "root";
          group = "wheel";
          permissions = "u+rx,g+x";
          capabilities = "cap_bpf,cap_perfmon+ep";
        };
      };
    };
}
