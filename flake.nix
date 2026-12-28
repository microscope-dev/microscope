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
      mkGoStable = targetPkgs: targetPkgs.go.overrideAttrs (_final: previous: {
        version = "1.27.1";
        src = targetPkgs.fetchurl {
          url = "https://go.dev/dl/go1.27.1.src.tar.gz";
          hash = "sha256-TkCKuuEm2Ra2FkYnGT8sVPDjyhMS1pO4bbRfhiqyOLE=";
        };

        patches = builtins.filter
          (patch: !(targetPkgs.lib.hasInfix "go_no_vendor_checks" (toString patch)))
          previous.patches;
      });
      goStable = mkGoStable pkgs;

      libcxx = pkgs.llvmPackages.libcxx;
      clangLibcxx = pkgs.writeShellScriptBin "clang++-libc++" ''
        exec ${pkgs.clang}/bin/clang++ -stdlib=libc++ -nostdinc++ \
          -isystem ${libcxx.dev}/include/c++/v1 \
          -L${libcxx}/lib -Wl,-rpath,${libcxx}/lib "$@"
      '';

      musl64 = pkgs.pkgsCross.musl64;

      pkgsStatic = pkgs.pkgsStatic;
      duckdbVersion = "1.5.5";
      duckdbGlibc = assert pkgs.duckdb.version == duckdbVersion; pkgs.duckdb;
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
      duckdbStaticMusl = assert pkgsStatic.duckdb.version == duckdbVersion; pkgsStatic.duckdb.overrideAttrs (old: {
        pname = "duckdb-static-musl";
        doInstallCheck = false;
        buildInputs = [ ];
        cmakeFlags = [
          "-DBUILD_SHARED_LIBS=OFF"
          "-DBUILD_SHELL=OFF"
          "-DBUILD_UNITTESTS=OFF"
          "-DBUILD_ODBC_DRIVER=FALSE"
          "-DJDBC_DRIVER=FALSE"
          "-DDISABLE_EXTENSION_LOAD=TRUE"
          "-DDUCKDB_EXTENSION_CONFIGS=${duckdbStaticExtConfig}"
          "-DSKIP_EXTENSIONS=jemalloc;parquet;icu;autocomplete;tpch;tpcds"
          "-DCMAKE_POSITION_INDEPENDENT_CODE=ON"
          "-DCMAKE_C_FLAGS=-fPIC"
          "-DCMAKE_CXX_FLAGS=-fPIC"
          "-DOVERRIDE_GIT_DESCRIBE=v${old.version}-0-g${old.rev}"
        ];
        ninjaFlags = [
          "duckdb_static"
          "core_functions_extension"
          "json_extension"
          "duckdb_generated_extension_loader"
        ];
        installPhase = ''
          runHook preInstall
          mkdir -p "$out" "$lib/lib" "$dev/include"
          cp -r ../src/include/duckdb.h ../src/include/duckdb.hpp ../src/include/duckdb "$dev/include/"
          mri=$(mktemp)
          echo "CREATE $lib/lib/libduckdb_static.a" > "$mri"
          find . -name 'lib*.a' ! -name 'libdummy_static_extension_loader.a' | sort | while read -r a; do
            echo "ADDLIB $a" >> "$mri"
          done
          echo "SAVE" >> "$mri"
          echo "END" >> "$mri"
          "$AR" -M < "$mri"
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
      debianDebs = [
        {
          hash = "sha256-wf2p57G/FbL6daI42KhxDhQv4UxyL8ZQxfxhTweMkHM=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20260906T023042Z/pool/main/p/python3.13/python3.13-minimal_3.13.5-2+deb13u5_amd64.deb"
            "https://deb.debian.org/debian/pool/main/p/python3.13/python3.13-minimal_3.13.5-2+deb13u5_amd64.deb"
          ];
        }
        {
          hash = "sha256-pKpqmox3+Hv+VF4dFOxCwAHRiazpDjqnXe7IgrOd7kk=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20260906T023042Z/pool/main/p/python3.13/libpython3.13-minimal_3.13.5-2+deb13u5_amd64.deb"
            "https://deb.debian.org/debian/pool/main/p/python3.13/libpython3.13-minimal_3.13.5-2+deb13u5_amd64.deb"
          ];
        }
        {
          hash = "sha256-2xYTIqNIHSwMO5o7mgPDqw4rFxj1S4h1X7Sj+TkWW4Q=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20260906T023042Z/pool/main/p/python3.13/libpython3.13-stdlib_3.13.5-2+deb13u5_amd64.deb"
            "https://deb.debian.org/debian/pool/main/p/python3.13/libpython3.13-stdlib_3.13.5-2+deb13u5_amd64.deb"
          ];
        }
        {
          hash = "sha256-S9exf/vrNnzh/vi2/wJTaiXyn8BzctG90+0eH6pblAk=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20260906T023042Z/pool/main/p/python3.13/libpython3.13-dev_3.13.5-2+deb13u5_amd64.deb"
            "https://deb.debian.org/debian/pool/main/p/python3.13/libpython3.13-dev_3.13.5-2+deb13u5_amd64.deb"
          ];
        }
        {
          hash = "sha256-lnqmJgVyEIHD6yoXZQYRp5KqgC12plEdGEAkJiPSBMk=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20260711T202405Z/pool/main/g/glibc/libc6_2.41-12+deb13u4_amd64.deb"
            "https://deb.debian.org/debian/pool/main/g/glibc/libc6_2.41-12+deb13u4_amd64.deb"
          ];
        }
        {
          hash = "sha256-AVvnQNYjatEUWC3qUAwdkH8p4W1tsAVmyjL7aNcayQ0=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20241029T234230Z/pool/main/z/zlib/zlib1g_1.3.dfsg+really1.3.1-1+b1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/z/zlib/zlib1g_1.3.dfsg+really1.3.1-1+b1_amd64.deb"
          ];
        }
        {
          hash = "sha256-/v+HR3LK6QSuTSTpF7NWZJUr7EtK6RAKTt2lp/p0aDI=";
          urls = [
            "https://snapshot.debian.org/archive/debian-security/20261016T061025Z/pool/updates/main/e/expat/libexpat1_2.9.0-1~deb13u1_amd64.deb"
            "https://security.debian.org/debian-security/pool/updates/main/e/expat/libexpat1_2.9.0-1~deb13u1_amd64.deb"
          ];
        }
        {
          hash = "sha256-Dr3DQN4zMzY5w8Y4dM1LFawug9+h7zBTt+769JGfT2g=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20250425T084555Z/pool/main/libf/libffi/libffi8_3.4.8-2_amd64.deb"
            "https://deb.debian.org/debian/pool/main/libf/libffi/libffi8_3.4.8-2_amd64.deb"
          ];
        }
        {
          hash = "sha256-y6TNoEJEteSBuxVSS8PJg6fRtvMwATubOBcGovy2UxA=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20240819T204354Z/pool/main/b/bzip2/libbz2-1.0_1.0.8-6_amd64.deb"
            "https://deb.debian.org/debian/pool/main/b/bzip2/libbz2-1.0_1.0.8-6_amd64.deb"
          ];
        }
        {
          hash = "sha256-s4rKsw8pW/EGamYy4xy9ChmA8pJLOAQM2hMdXepThOw=";
          urls = [
            "https://snapshot.debian.org/archive/debian-security/20261007T211543Z/pool/updates/main/x/xz-utils/liblzma5_5.8.1-1+deb13u2_amd64.deb"
            "https://security.debian.org/debian-security/pool/updates/main/x/xz-utils/liblzma5_5.8.1-1+deb13u2_amd64.deb"
          ];
        }
        {
          hash = "sha256-/xa8BIvNfRslYJRFC3nHeUfY52/iokvZm5ECHVkfoHQ=";
          urls = [
            "https://snapshot.debian.org/archive/debian-security/20260930T060347Z/pool/updates/main/o/openssl/libssl3t64_3.5.7-1~deb13u3_amd64.deb"
            "https://security.debian.org/debian-security/pool/updates/main/o/openssl/libssl3t64_3.5.7-1~deb13u3_amd64.deb"
          ];
        }
        {
          hash = "sha256-CkWa2v/ZARCfeBGrZfWOepV7SQfQVTnPPRGE79zeBGg=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20260714T142842Z/pool/main/s/sqlite3/libsqlite3-0_3.46.1-7+deb13u2_amd64.deb"
            "https://deb.debian.org/debian/pool/main/s/sqlite3/libsqlite3-0_3.46.1-7+deb13u2_amd64.deb"
          ];
        }
        {
          hash = "sha256-wb9MTD/0jFf6v5MwfftWmWtgz6M5J6/EFYtds2+ych4=";
          urls = [
            "https://snapshot.debian.org/archive/debian-security/20260814T165831Z/pool/updates/main/u/util-linux/libuuid1_2.41.5-0+deb13u1_amd64.deb"
            "https://security.debian.org/debian-security/pool/updates/main/u/util-linux/libuuid1_2.41.5-0+deb13u1_amd64.deb"
          ];
        }
        {
          hash = "sha256-R7qi4RV5WDZUWDoGa2m9Wl0vIkIwgfcH7WwMO6bVOLc=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20250306T211336Z/pool/main/n/ncurses/libncursesw6_6.5+20250216-2_amd64.deb"
            "https://deb.debian.org/debian/pool/main/n/ncurses/libncursesw6_6.5+20250216-2_amd64.deb"
          ];
        }
        {
          hash = "sha256-i59qeYPpQYVk5IpidRjeTAORe1bv5o1/PpO9j/+hzBA=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20250306T211336Z/pool/main/n/ncurses/libtinfo6_6.5+20250216-2_amd64.deb"
            "https://deb.debian.org/debian/pool/main/n/ncurses/libtinfo6_6.5+20250216-2_amd64.deb"
          ];
        }
        {
          hash = "sha256-7q3ytedVyfGDiD/uotm1soVgKEJ11fVNPlXQkjsdCWc=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20241213T203501Z/pool/main/r/readline/libreadline8t64_8.2-6_amd64.deb"
            "https://deb.debian.org/debian/pool/main/r/readline/libreadline8t64_8.2-6_amd64.deb"
          ];
        }
        {
          hash = "sha256-DrwUTWYuMZeYLRvzp7izXKhF5UxogR3gMosfDXxnWFw=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20250117T031715Z/pool/main/libx/libxcrypt/libcrypt1_4.4.38-1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/libx/libxcrypt/libcrypt1_4.4.38-1_amd64.deb"
          ];
        }
        {
          hash = "sha256-PHGRe0kNGheu1DGWonh6JW7PBgUmzbICFqdL7cBhsVA=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20250315T204837Z/pool/main/g/gcc-14/libgcc-s1_14.2.0-19_amd64.deb"
            "https://deb.debian.org/debian/pool/main/g/gcc-14/libgcc-s1_14.2.0-19_amd64.deb"
          ];
        }
      ];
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

      debianNodeDebs = [
        {
          hash = "sha256-TALvw5m782oLUQJOfRAkpSYPXtyPhVOj7TObzEPTsrM=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/a/acorn/node-acorn_8.17.0+ds+~cs28.27.25-1_all.deb"
            "https://deb.debian.org/debian/pool/main/a/acorn/node-acorn_8.17.0+ds+~cs28.27.25-1_all.deb"
          ];
        }
        {
          hash = "sha256-xTdqUhSn3AXnBHp34ydtYjrrjMSV/HsSVaAKGdkTY+k=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/a/ada-url/libada-url0-3_3.4.4-1+b1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/a/ada-url/libada-url0-3_3.4.4-1+b1_amd64.deb"
          ];
        }
        {
          hash = "sha256-BEmGxL9wtilx+IhoXxFoMSOjJv6wKVv1VeU0bt5/hho=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/b/brotli/libbrotli1_1.2.0-4+b1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/b/brotli/libbrotli1_1.2.0-4+b1_amd64.deb"
          ];
        }
        {
          hash = "sha256-wMEvHpML0R8xF9S0Bv5GLa2t6nq/MLp3sYPd9qVm4xo=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/c/c-ares/libcares2_1.34.8-1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/c/c-ares/libcares2_1.34.8-1_amd64.deb"
          ];
        }
        {
          hash = "sha256-fcxkBLRK2KnVjoPB6Yfuy01qJGI6kkOO6xGCntESljU=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/g/gcc-16/gcc-16-base_16.2.0-3_amd64.deb"
            "https://deb.debian.org/debian/pool/main/g/gcc-16/gcc-16-base_16.2.0-3_amd64.deb"
          ];
        }
        {
          hash = "sha256-5xbci6rSfohMRf+Dp2lVBHp6njOoDpT5RZ7pluu4ALA=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/g/gcc-16/libgcc-s1_16.2.0-3_amd64.deb"
            "https://deb.debian.org/debian/pool/main/g/gcc-16/libgcc-s1_16.2.0-3_amd64.deb"
          ];
        }
        {
          hash = "sha256-fJ4aiebAuSAmmZV7RpwG0LhvXJfobB/5ErZQLd2Hk7Y=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/g/gcc-16/libstdc++6_16.2.0-3_amd64.deb"
            "https://deb.debian.org/debian/pool/main/g/gcc-16/libstdc++6_16.2.0-3_amd64.deb"
          ];
        }
        {
          hash = "sha256-XHFxXFEQO+tPu6n+n43/YEr2YQ36cccL/zQvVKeGCAM=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/g/glibc/libc6_2.43-7_amd64.deb"
            "https://deb.debian.org/debian/pool/main/g/glibc/libc6_2.43-7_amd64.deb"
          ];
        }
        {
          hash = "sha256-irrkC14r/KWPvIODKbSPUlyYRj6TC40+0HXQyelgpXo=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/g/glibc/libc-gconv-modules-extra_2.43-7_amd64.deb"
            "https://deb.debian.org/debian/pool/main/g/glibc/libc-gconv-modules-extra_2.43-7_amd64.deb"
          ];
        }
        {
          hash = "sha256-3JGOpsvnu2/upDqsOSCoaincxfr0xW2PCUhAj5B22GY=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/i/icu/libicu78_78.3-2_amd64.deb"
            "https://deb.debian.org/debian/pool/main/i/icu/libicu78_78.3-2_amd64.deb"
          ];
        }
        {
          hash = "sha256-e4VIBWBRa03+QdKWK0u6nEpi3nepD/MRx7kIfPElMjk=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/libh/libhdr-histogram/libhdr-histogram6_0.11.8-4+b2_amd64.deb"
            "https://deb.debian.org/debian/pool/main/libh/libhdr-histogram/libhdr-histogram6_0.11.8-4+b2_amd64.deb"
          ];
        }
        {
          hash = "sha256-1G3p+klPA+WsaXTjTO4HFZ1gCULlDQNqGXYxWO0G6MU=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/libu/libuv1/libuv1-dev_1.53.0-1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/libu/libuv1/libuv1-dev_1.53.0-1_amd64.deb"
          ];
        }
        {
          hash = "sha256-NkaqW4UT3Fes4k3+ZYK6VmbhQeuHa3SU6QCHdsnUGZk=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/libu/libuv1/libuv1t64_1.53.0-1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/libu/libuv1/libuv1t64_1.53.0-1_amd64.deb"
          ];
        }
        {
          hash = "sha256-k+eTDkwluRjx3ZgMwcbUSHZUokj1+nHqy5du17vpVL0=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/libz/libzstd/libzstd1_1.5.7+dfsg-4_amd64.deb"
            "https://deb.debian.org/debian/pool/main/libz/libzstd/libzstd1_1.5.7+dfsg-4_amd64.deb"
          ];
        }
        {
          hash = "sha256-BRn0mPp71M62DVQGZ53G5E80jQwKysi811o0pbUVVog=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/l/llhttp/libllhttp9.4_9.4.3+~cs12.11.9-2_amd64.deb"
            "https://deb.debian.org/debian/pool/main/l/llhttp/libllhttp9.4_9.4.3+~cs12.11.9-2_amd64.deb"
          ];
        }
        {
          hash = "sha256-GeUg5NRbANtOM/TkhxqzEZkvk6ccTU2LeFlKcYZyjg4=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/l/llhttp/node-llhttp_9.4.3+~cs12.11.9-2_all.deb"
            "https://deb.debian.org/debian/pool/main/l/llhttp/node-llhttp_9.4.3+~cs12.11.9-2_all.deb"
          ];
        }
        {
          hash = "sha256-z3awqqca+v0bPNnk0j3eE/xDbWt+amodldj8bHNe+tI=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/nghttp2/libnghttp2-14_1.70.0-1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/n/nghttp2/libnghttp2-14_1.70.0-1_amd64.deb"
          ];
        }
        {
          hash = "sha256-mKHEZr/2uvZ4DEt2XsZl5oRCS/eQdDmTm1+xFg7eA5w=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/node-balanced-match/node-balanced-match_2.0.0-1_all.deb"
            "https://deb.debian.org/debian/pool/main/n/node-balanced-match/node-balanced-match_2.0.0-1_all.deb"
          ];
        }
        {
          hash = "sha256-cP8TIuE0GNKkaey96ZjSd6XsufQs5QcStebnEu19Yzw=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/node-brace-expansion/node-brace-expansion_2.1.7+~1.1.2-1_all.deb"
            "https://deb.debian.org/debian/pool/main/n/node-brace-expansion/node-brace-expansion_2.1.7+~1.1.2-1_all.deb"
          ];
        }
        {
          hash = "sha256-NDioz39olotc/MD6WoUHNqc83MTn8Y5V8mIf0rkJYaU=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/node-corepack/node-corepack_0.35.0-2_all.deb"
            "https://deb.debian.org/debian/pool/main/n/node-corepack/node-corepack_0.35.0-2_all.deb"
          ];
        }
        {
          hash = "sha256-r7+HAE9VjGCojkQi4KbYfiKeBtfkVhSwCg45EIKvD1A=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/node-debug/node-debug_4.4.3+~4.1.13-1_all.deb"
            "https://deb.debian.org/debian/pool/main/n/node-debug/node-debug_4.4.3+~4.1.13-1_all.deb"
          ];
        }
        {
          hash = "sha256-6v7P8Xu1PHUB+iNG4keOnE/9KS5mUfJpGXLkZDx+B78=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/nodejs/libnode137_24.22.0+dfsg+~cs24.19.2-2_amd64.deb"
            "https://deb.debian.org/debian/pool/main/n/nodejs/libnode137_24.22.0+dfsg+~cs24.19.2-2_amd64.deb"
          ];
        }
        {
          hash = "sha256-e/LK9IS4iu3M1K6NtsWEFtLjWs/eiYcVGdJNOAalD8g=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/nodejs/libnode-dev_24.22.0+dfsg+~cs24.19.2-2_amd64.deb"
            "https://deb.debian.org/debian/pool/main/n/nodejs/libnode-dev_24.22.0+dfsg+~cs24.19.2-2_amd64.deb"
          ];
        }
        {
          hash = "sha256-IGZztI0JWGqX0WrQWYR0snGaWqufZJN8dSGJkLlNGW4=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/nodejs/nodejs_24.22.0+dfsg+~cs24.19.2-2_amd64.deb"
            "https://deb.debian.org/debian/pool/main/n/nodejs/nodejs_24.22.0+dfsg+~cs24.19.2-2_amd64.deb"
          ];
        }
        {
          hash = "sha256-lMmbXCDdMT75F+dKnBAKao2szVsmHYunh+QXEwobCvE=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/node-lru-cache/node-lru-cache_11.2.7-7_all.deb"
            "https://deb.debian.org/debian/pool/main/n/node-lru-cache/node-lru-cache_11.2.7-7_all.deb"
          ];
        }
        {
          hash = "sha256-dwEmEC4k2Obwn8+9ZlZbA6dwN5GDN7IS4Tc2e8pTHGo=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/node-minimatch/node-minimatch_9.0.7-2_all.deb"
            "https://deb.debian.org/debian/pool/main/n/node-minimatch/node-minimatch_9.0.7-2_all.deb"
          ];
        }
        {
          hash = "sha256-ccmp+LU8wVRbiHNdxPSH8t6ytaQjy9lRROoY0cMYfec=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/node-ms/node-ms_2.1.3+~cs0.7.31-3_all.deb"
            "https://deb.debian.org/debian/pool/main/n/node-ms/node-ms_2.1.3+~cs0.7.31-3_all.deb"
          ];
        }
        {
          hash = "sha256-SpeORpddSNE+ZviCo77t0GTXUHPSSaojAk2CwwOkd4E=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/node-semver/node-semver_7.7.4+~cs9.7.4-2_all.deb"
            "https://deb.debian.org/debian/pool/main/n/node-semver/node-semver_7.7.4+~cs9.7.4-2_all.deb"
          ];
        }
        {
          hash = "sha256-fV9sTDUh2o3lJAaG+O6apctUT31cXLWpgWByXcXIRi4=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/node-undici/node-undici_8.12.2+dfsg+~cs3.2.3-2_all.deb"
            "https://deb.debian.org/debian/pool/main/n/node-undici/node-undici_8.12.2+dfsg+~cs3.2.3-2_all.deb"
          ];
        }
        {
          hash = "sha256-xk43++pA3gErWa2/ph5wO1LBJxPzTL/S1ASevMVJ8nA=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/n/node-xtend/node-xtend_4.0.2-3_all.deb"
            "https://deb.debian.org/debian/pool/main/n/node-xtend/node-xtend_4.0.2-3_all.deb"
          ];
        }
        {
          hash = "sha256-Cg7IT+hgxck8dNU8uwca6geTMno3YbSDCA6de3PCGzc=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/o/openssl/libssl3t64_3.6.5-1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/o/openssl/libssl3t64_3.6.5-1_amd64.deb"
          ];
        }
        {
          hash = "sha256-g8VnsG+hNEB16A9+JDIKxS2RA5huq5CNOICehMewAjY=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/o/openssl/libssl-dev_3.6.5-1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/o/openssl/libssl-dev_3.6.5-1_amd64.deb"
          ];
        }
        {
          hash = "sha256-grfAVvff2R5O7bGgc41lWGe24TvSXOA0BunPRk6TRa0=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/o/openssl/openssl-provider-legacy_3.6.5-1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/o/openssl/openssl-provider-legacy_3.6.5-1_amd64.deb"
          ];
        }
        {
          hash = "sha256-a/6rvWHKfNM89MReTj0vzHMWO9Q4fUkuvMo3tjOsqTg=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/s/simdjson/libsimdjson33_4.6.11-1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/s/simdjson/libsimdjson33_4.6.11-1_amd64.deb"
          ];
        }
        {
          hash = "sha256-vdKWSJWe2eniMcLw1Son9RGKaWYUnV1A8CwGrGiR2O0=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/s/simdutf/libsimdutf35_9.3.0+really9.1.2-1_amd64.deb"
            "https://deb.debian.org/debian/pool/main/s/simdutf/libsimdutf35_9.3.0+really9.1.2-1_amd64.deb"
          ];
        }
        {
          hash = "sha256-u/E8kyZ2TQXjfmWQ3r2qbzOva9gi48oSBHidnR3COxE=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/s/sqlite3/libsqlite3-0_3.53.4-2_amd64.deb"
            "https://deb.debian.org/debian/pool/main/s/sqlite3/libsqlite3-0_3.53.4-2_amd64.deb"
          ];
        }
        {
          hash = "sha256-UsWFsHvqcu82353dXRk39HOdPK7AV9gnlUuuwlYpJlE=";
          urls = [
            "https://snapshot.debian.org/archive/debian/20261022T203737Z/pool/main/z/zlib/zlib1g_1.3.dfsg+really1.3.2-3_amd64.deb"
            "https://deb.debian.org/debian/pool/main/z/zlib/zlib1g_1.3.dfsg+really1.3.2-3_amd64.deb"
          ];
        }
      ];
      node26 = nodeOfficial { version = "26.15.1"; hash = "sha256-OC5/iklsJC/PogY9I9eQTLWwYppssFniZUjwR1EeQa4="; };
      nodes = pkgs.linkFarm "node" [
        { name = "26"; path = node26; }
        { name = "24"; path = nodeOfficial { version = "24.22.1"; hash = "sha256-bBcqmrZxj3uAH7WnvUhq8u5eMnWAhqBLhPzOKqdwleY="; }; }
        { name = "22"; path = nodeOfficial { version = "22.23.4"; hash = "sha256-GAW8015oFVWb0uuX20ONP9sOs6XmqXe3wbrcp2M36c4="; }; }
        { name = "nixpkgs-24"; path = nodeNixpkgs "24" pkgs.nodejs_24; }
        { name = "debian-24"; path = nodeDebian { version = "24"; debs = debianNodeDebs; }; }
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

        mkdir -p "$build/f0" "$build/f2"
        gfortran -g -Wall -Werror -Wno-maybe-uninitialized -J "$build/f0" -O0 -o "$out/values-fortran-o0" "$src/fortran/values.f90"
        gfortran -g -Wall -Werror -Wno-maybe-uninitialized -J "$build/f2" -O2 -o "$out/values-fortran-o2" "$src/fortran/values.f90"

        ldc2 -g -w -O0 "-od=$build/d0" "-of=$out/values-d-o0" "$src/d/values.d"
        ldc2 -g -w -O0 "-od=$build/dc0" "-of=$out/containers-d-o0" "$src/d/containers.d"
        ldc2 -g -w -O2 "-od=$build/dc2" "-of=$out/containers-d-o2" "$src/d/containers.d"

        nim c --skipUserCfg --skipParentCfg --hints:off --warningAsError:on --debugger:native \
          --cc:gcc --opt:none "--nimcache:$build/nim0" "--out:$out/values-nim-gcc-o0" "$src/nim/values.nim"
        nim c --skipUserCfg --skipParentCfg --hints:off --warningAsError:on --debugger:native \
          --cc:clang --opt:speed "--nimcache:$build/nim2" "--out:$out/values-nim-clang-o2" "$src/nim/values.nim"

        mkdir -p "$build/ada0" "$build/ada2"
        (cd "$build/ada0" && gnatmake -q -g -gnat2022 -gnatwa -gnatwe -O0 -o "$out/values-ada-o0" "$src/ada/values.adb")
        (cd "$build/ada2" && gnatmake -q -g -gnat2022 -gnatwa -gnatwe -O2 -o "$out/values-ada-o2" "$src/ada/values.adb")

        nuke-refs \
          -e "${pkgs.glibc}" \
          -e "${pkgs.gcc-unwrapped.lib}" \
          -e "${pkgs.gcc-unwrapped.libgcc}" \
          -e "${pkgs.gfortran15.cc.lib}" \
          "$out"/*
        remove-references-to -t "$src" -t "${pkgs.ldc.include}" "$out"/*
      '';

      tokioFixtureCrates = pkgs.symlinkJoin {
        name = "tokio-fixture-crates";
        paths = map (lockFile: pkgs.rustPlatform.importCargoLock { inherit lockFile; }) [
          ./tests/fixtures/rust/tokio/Cargo.lock
          ./tests/fixtures/rust/tokio/tokio-1.51/Cargo.lock
          ./tests/fixtures/rust/tokio/tokio-1.53/Cargo.lock
        ];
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

      default = pkgs.mkShell {
        NIX_HARDENING_ENABLE = "";
        MICROSCOPE_BENCH_CORPUS = "${benchCorpus}";
        MICROSCOPE_GALLERY_FIXTURES = "${galleryFixtures}";
        MICROSCOPE_ZIG_VERSION = zigVersion;

        GLIBC_STATIC_LIBRARIES = "${pkgs.glibc.static}/lib";

        GLIBC_LIBRARIES = "${pkgs.glibc}/lib";

        MICROSCOPE_UBUNTU_GLIBC = "${ubuntuGlibcs}";

        MICROSCOPE_CPYTHON = "${cpython}";

        MICROSCOPE_NODE = "${nodes}";

        MICROSCOPE_TSX = "${pkgs.tsx}/lib/tsx";
        MICROSCOPE_ESBUILD = "${pkgs.esbuild}/bin/esbuild";

        MICROSCOPE_V8_TORQUE = "${v8Torques}";

        MICROSCOPE_FIXTURE_CRATES = "${tokioFixtureCrates}";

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

        SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        NIX_SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        DUCKDB_LIB_DIR = "${duckdbGlibc.lib}/lib";
        DUCKDB_INCLUDE_DIR = "${duckdbGlibc.dev}/include";
        MICROSCOPE_DUCKDB_STATIC_LIB_DIR = "${duckdbStaticMusl.lib}/lib";
        MICROSCOPE_DUCKDB_STATIC_INCLUDE_DIR = "${duckdbStaticMusl.dev}/include";
        RUSTFLAGS = "-C link-arg=-fuse-ld=mold -C link-arg=-Wl,--dynamic-linker=${pkgs.glibc}/lib/ld-linux-x86-64.so.2 -C link-arg=-Wl,-rpath,${duckdbGlibc.lib}/lib";

        CC_x86_64_unknown_linux_musl = "${pkgsStatic.stdenv.cc}/bin/x86_64-unknown-linux-musl-gcc";
        AR_x86_64_unknown_linux_musl = "${pkgsStatic.stdenv.cc.bintools}/bin/x86_64-unknown-linux-musl-ar";
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "${pkgsStatic.stdenv.cc}/bin/x86_64-unknown-linux-musl-gcc";
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS = "-C target-feature=+crt-static -C link-self-contained=no -C link-arg=-fuse-ld=mold -L ${muslPicGccCc.lib}/x86_64-unknown-linux-musl/lib -L ${pkgsStatic.llvmPackages.libunwind}/lib";
        MICROSCOPE_MUSL_VERSION = pkgsStatic.musl.version;

        MICROSCOPE_BPF_CLANG = "${pkgs.llvmPackages.clang-unwrapped}/bin/clang";
        MICROSCOPE_BPF_INCLUDE = "${pkgs.libbpf}/include:${pkgs.linuxHeaders}/include";

        MICROSCOPE_SDK_CHECKS = "1";

        MICROSCOPE_ADVISORY_DB = "${advisory-db}";
        MICROSCOPE_ADVISORY_DB_DATE = toString advisory-db.lastModified;
        packages = with pkgs; [
          rust
          cargo-fuzz
          cargo-mutants
          cargo-nextest

          cargo-deny
          cargo-vet
          cargo-auditable
          cargo-audit
          just
          gcc
          mold
          clang
          clangLibcxx
          llvmPackages.bintools
          muslGcc
          muslClang

          patchelf
          gdb
          lldb

          dwz

          systemd
          git
          jq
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
          pkg-config
          util-linux
          nodejs_24
          pnpm_12
          xvfb
        ];
      };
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
              cargo build --offline --locked --manifest-path views/visualizers-wasm/Cargo.toml \
                --target wasm32-unknown-unknown --release \
                -j "$NIX_BUILD_CORES"
              runHook postBuild
            '';
            installPhase = ''
              runHook preInstall
              install -Dm644 target/wasm32-unknown-unknown/wasm/microscope_wasm.wasm \
                "$out/microscope.wasm"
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
      darwinDuckdb = assert darwinPkgs.duckdb.version == duckdbVersion; darwinPkgs.duckdb;
      darwinDuckdbStatic = darwinPkgs.runCommand "duckdb-static-darwin-${duckdbVersion}" {
        nativeBuildInputs = [ darwinPkgs.llvmPackages.bintools-unwrapped ];
      } ''
        mkdir -p "$out/lib"
        llvm-libtool-darwin -static -o "$out/lib/libduckdb_static.a" \
          ${darwinDuckdb.lib}/lib/libduckdb_static.a \
          ${darwinDuckdb.lib}/lib/libduckdb_generated_extension_loader.a \
          ${darwinDuckdb.lib}/lib/lib*_extension.a
      '';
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
        DUCKDB_LIB_DIR = "${darwinDuckdbStatic}/lib";
        DUCKDB_INCLUDE_DIR = "${darwinDuckdb.dev}/include";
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
          while IFS= read -r nix_iconv; do
            [ -n "$nix_iconv" ] && llvm-install-name-tool -change "$nix_iconv" /usr/lib/libiconv.2.dylib "$out/bin/microscope"
          done < <(llvm-objdump --macho --dylibs-used "$out/bin/microscope" | awk '/\/nix\/store\/.*\/libiconv\.2\.dylib/ { print $1 }')
          llvm-strip -x "$out/bin/microscope"
          rcodesign sign \
            --entitlements-xml-file "${darwinDebuggerEntitlements}" \
            --code-signature-flags runtime \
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
        MICROSCOPE_ADVISORY_DB = "${advisory-db}";
        MICROSCOPE_ADVISORY_DB_DATE = toString advisory-db.lastModified;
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

      darwinDefault = darwinPkgs.mkShell (darwinCoreEnv // darwinWebEnv // {
        MICROSCOPE_ZIG_VERSION = zigVersion;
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
