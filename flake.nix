{
  description = "Terminal dashboard that turns Jira issues into coding-agent sessions in Git worktrees and Rex tabs";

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
    in
    {
      packages = forAllSystems (pkgs: rec {
        workgents = pkgs.rustPlatform.buildRustPackage {
          pname = "workgents";
          version = cargo.package.version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;

          # Worktree tests drive a real `git`.
          nativeCheckInputs = [ pkgs.git ];

          meta = {
            description = cargo.package.description;
            homepage = "https://github.com/skippednote/workgents";
            license = pkgs.lib.licenses.mit;
            mainProgram = "workgents";
            platforms = pkgs.lib.platforms.unix;
          };
        };
        default = workgents;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.workgents ];
          packages = [
            pkgs.clippy
            pkgs.rustfmt
          ];
        };
      });
    };
}
