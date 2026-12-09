{
  description = "Terminal dashboard that turns Jira and GitHub issues into coding-agent sessions in Git worktrees and Rex tabs";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      cargo = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      # Written by .github/workflows/nix-release.yml after each GitHub Release.
      release = builtins.fromJSON (builtins.readFile ./nix/release.json);

      meta = pkgs: {
        description = cargo.package.description;
        homepage = "https://github.com/skippednote/workgents";
        license = pkgs.lib.licenses.mit;
        mainProgram = "workgents";
        platforms = pkgs.lib.platforms.unix;
      };
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          system = pkgs.stdenv.hostPlatform.system;
          asset = release.assets.${system} or null;
        in
        pkgs.lib.fix (out: {
          # Built from this checkout, tests included. Slow: compiles every dependency.
          workgents-src = pkgs.rustPlatform.buildRustPackage {
            pname = "workgents";
            version = cargo.package.version;
            src = pkgs.lib.cleanSource ./.;
            cargoLock.lockFile = ./Cargo.lock;
            # Worktree tests drive a real `git`.
            nativeCheckInputs = [ pkgs.git ];
            meta = meta pkgs;
          };

          # Until the first release exists for this platform, build from source.
          workgents = out.workgents-bin or out.workgents-src;
          default = out.workgents;
        }
        // pkgs.lib.optionalAttrs (asset != null) {
          # The binary from the latest GitHub Release: a download, not a compile.
          workgents-bin = pkgs.stdenvNoCC.mkDerivation {
            pname = "workgents";
            version = release.version;
            src = pkgs.fetchurl { inherit (asset) url hash; };
            nativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              pkgs.autoPatchelfHook
            ];
            buildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              pkgs.stdenv.cc.cc.lib
            ];
            installPhase = ''
              runHook preInstall
              install -Dm755 workgents $out/bin/workgents
              runHook postInstall
            '';
            # Leave the macOS code signature from the release build untouched.
            dontStrip = true;
            meta = meta pkgs;
          };
        })
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.workgents-src ];
          packages = [
            pkgs.clippy
            pkgs.rustfmt
          ];
        };
      });
    };
}
