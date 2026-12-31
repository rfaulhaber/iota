{
  description = "iota: a new text editor";

  inputs = {
    flake-parts.url = "github:hercules-ci/flake-parts";
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = inputs @ {
    self,
    flake-parts,
    ...
  }: let
    cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
    projectName = cargoToml.package.name;
  in
    flake-parts.lib.mkFlake {inherit inputs;} {
      imports = [];
      flake.overlays.rustOverlay = inputs.rust-overlay.overlays.default;
      systems = [
        "x86_64-linux"
        "aarch64-darwin"
        "aarch64-linux"
      ];

      perSystem = {
        config,
        self',
        inputs',
        pkgs,
        system,
        ...
      }: let
        # GUI clients (docs/gui.org, GC slices): winit/wgpu binaries dlopen
        # these at runtime, and a Nix-built binary finds them only through
        # its own library path — libGL covers the EGL/GL fallback wgpu probes
        # when Vulkan is unavailable. Linux only; macOS links its frameworks.
        guiRuntimeLibs = pkgs.lib.optionals pkgs.stdenv.isLinux (with pkgs; [
          wayland
          libxkbcommon
          vulkan-loader
          libGL
          libx11
          libxcursor
          libxrandr
          libxi
          libxcb
        ]);
      in {
        _module.args.pkgs = import inputs.nixpkgs {
          inherit system;
          overlays = [
            self.overlays.rustOverlay
          ];
        };

        formatter = pkgs.alejandra;

        packages = {
          ${projectName} = pkgs.rustPlatform.buildRustPackage {
            pname = projectName;
            version = cargoToml.workspace.package.version;
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs =
              [pkgs.makeWrapper]
              ++ pkgs.lib.optional pkgs.stdenv.isLinux pkgs.desktop-file-utils;
            # The desktop entry and icon a launcher lists the GUI by.
            postInstall = pkgs.lib.optionalString pkgs.stdenv.isLinux ''
              cp -r assets/linux/share $out/
              desktop-file-validate $out/share/applications/*.desktop
            '';
            # `nix run github:rfaulhaber/iota -- --gui` opens a window only
            # if the wrapped binary can find the GUI's runtime libraries.
            postFixup = pkgs.lib.optionalString pkgs.stdenv.isLinux ''
              wrapProgram $out/bin/${projectName} \
                --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath guiRuntimeLibs}
            '';
            meta = {
              description = "A text editor with a Rust core and a Lua runtime";
              homepage = "https://github.com/rfaulhaber/iota";
              license = pkgs.lib.licenses.agpl3Plus;
              mainProgram = projectName;
              platforms = pkgs.lib.platforms.unix;
            };
          };
          default = self'.packages.${projectName};
        };

        devShells.default = pkgs.mkShell {
          packages = with pkgs; [
            (rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
            rust-analyzer
            cargo-nextest
            cargo-release
            codegraph
          ];
          # parley/fontique links system fontconfig at build time (GC-0 spike
          # B finding); harmless for the rest of the workspace.
          nativeBuildInputs = [pkgs.pkg-config];
          buildInputs = [pkgs.fontconfig];
          env.LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath guiRuntimeLibs;
        };
      };

      flake = {};
    };
}
