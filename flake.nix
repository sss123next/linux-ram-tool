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
          # Единственный disk-backed rw-маунт здесь (/home/sss/git) примонтирован
          # noexec, а `/` и `/home/sss` — tmpfs. Выбор не наш: target обязан жить
          # в tmpfs, а значит каждый гигабайт кэша вычитается из RAM. Отсюда
          # debuginfo=0: DWARF — самая толстая часть target, тестам он не нужен.
          CARGO_TARGET_DIR = "/tmp/linux-ram-tool-target";
          CARGO_PROFILE_DEV_DEBUG = "0";
          CARGO_PROFILE_TEST_DEBUG = "0";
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