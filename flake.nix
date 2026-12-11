{
  description = "IDE-style autocomplete for your terminal on macOS, Linux and Windows";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      forAllSystems = nixpkgs.lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "lig";
            version = (nixpkgs.lib.importTOML ./Cargo.toml).package.version;
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            # The `git add` completion tests run git.
            nativeCheckInputs = [ pkgs.git ];
            # PTY tests need an existing HOME for their child process's working directory.
            preCheck = ''
              export HOME="$TMPDIR"
            '';
            meta = {
              description = "IDE-style autocomplete for your terminal on macOS, Linux and Windows";
              homepage = "https://github.com/KevenGoncalves/lig";
              license = nixpkgs.lib.licenses.mit;
              mainProgram = "lig";
              platforms = nixpkgs.lib.platforms.linux ++ [ "aarch64-darwin" ];
            };
          };
        }
      );

      homeModules.default = import ./nix/home-manager.nix self;

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.mkShell {
            inputsFrom = [ self.packages.${system}.default ];
            packages = with pkgs; [
              rustfmt
              rust-analyzer
              # PTY tests (tests/*.py, tools/try-fish.py)
              python3
              fish
              zsh
              bashInteractive
              tmux
              # tools/update-fig-specs.sh
              git
              nodejs
            ];
          };
        }
      );
    };
}
