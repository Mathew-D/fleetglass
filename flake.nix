{
  description = "Fleetglass: live EVE client thumbnails for Umbriel/Wayland";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          src = pkgs.lib.cleanSource ./.;
          version = (pkgs.lib.importTOML ./Cargo.toml).package.version;
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "fleetglass";
            inherit version src;

            cargoLock.lockFile = ./Cargo.lock;

            nativeBuildInputs = [
              pkgs.pkg-config
            ];

            buildInputs = [
              pkgs.gtk4
              pkgs.libepoxy
              pkgs.libgbm
            ];

            meta = with pkgs.lib; {
              description = "Live EVE Online client thumbnails for Umbriel/Wayland";
              mainProgram = "fleetglass";
              license = licenses.mit;
              platforms = [
                "x86_64-linux"
                "aarch64-linux"
              ];
            };

            postInstall = ''
              install -Dm644 $src/assets/fleetglass.svg \
                $out/share/icons/hicolor/scalable/apps/fleetglass.svg
              install -Dm644 $src/assets/fleetglass.png \
                $out/share/icons/hicolor/64x64/apps/fleetglass.png

              mkdir -p $out/share/applications
              cat > $out/share/applications/fleetglass.desktop <<EOF
              [Desktop Entry]
              Type=Application
              Name=Fleetglass
              GenericName=EVE Client Previewer
              Comment=Live thumbnail previews for multiboxing EVE Online
              Exec=$out/bin/fleetglass
              Icon=fleetglass
              Terminal=false
              Categories=Game;Utility;
              Keywords=EVE;multibox;preview;thumbnail;
              StartupNotify=false
              StartupWMClass=fleetglass
              Actions=Settings;

              [Desktop Action Settings]
              Name=Settings
              Exec=$out/bin/fleetglass --settings
              EOF
            '';
          };
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              cargo
              rustc
              pkg-config
              gtk4
              libepoxy
              libgbm
            ];

            # src/gbm.rs links with #[link(name = "gbm")], so rustc needs
            # libgbm on the linker search path.
            LIBRARY_PATH = pkgs.lib.makeLibraryPath [
              pkgs.gtk4
              pkgs.libepoxy
              pkgs.libgbm
            ];
          };
        }
      );
    };
}
