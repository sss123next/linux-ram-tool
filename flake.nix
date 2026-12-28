{
  description = "linux-ram-tool — мониторинг и управление RAM (Rust + ratatui)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; config = { }; };

        nativeBuildInputs = with pkgs; [ cargo rustc gcc pkg-config ];

        shellInputs = nativeBuildInputs ++ (with pkgs; [
          rustfmt clippy cargo-edit bacon
        ]);
      in
      {
        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = "linux-ram-tool";
          version = "0.1.0";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          inherit nativeBuildInputs;
          doCheck = false;
          meta = with nixpkgs.lib; {
            description = "RAM monitoring and management — full accounting ledger";
            license = licenses.gpl3Only;
            mainProgram = "linux-ram-tool";
            platforms = platforms.linux;
          };
        };

        devShells.default = pkgs.mkShell {
          inherit nativeBuildInputs;
          buildInputs = shellInputs;
          # /home смонтирован noexec — target только на tmpfs
          CARGO_TARGET_DIR = "/tmp/linux-ram-tool-target";
          shellHook = ''
            echo "❄️  linux-ram-tool devShell"
            echo "   Rust:  $(rustc --version)"
            echo "   Cargo: $(cargo --version)"
            echo "   Target: $CARGO_TARGET_DIR"
            echo ""
            echo "   Commands:"
            echo "     cargo check / build / test / clippy — внутри nix develop"
          '';
        };
      });
}