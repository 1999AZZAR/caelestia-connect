{
  description = "Development shell for the Rust Caelestia Connect daemon";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs = { nixpkgs, ... }: {
    packages = nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ] (system:
      let pkgs = import nixpkgs { inherit system; };
      in {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "caelestia-connectd-rust";
          version = "1.3.1";
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.dbus pkgs.openssl pkgs.libxkbcommon ];
          # The layout tests compile real keymaps.
          XKB_CONFIG_ROOT = "${pkgs.xkeyboard_config}/share/X11/xkb";
        };
      });
    devShells = nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ] (system:
      let pkgs = import nixpkgs { inherit system; };
      in {
        default = pkgs.mkShell {
          packages = with pkgs; [ cargo rustc rustfmt clippy pkg-config dbus openssl libxkbcommon ];
        };
      });
  };
}
