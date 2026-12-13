{
  inputs,
  lib,
  ...
}: let
  customLib = import (inputs.infra-nixCfg + "/lib/custom.nix") {inherit (inputs.nixpkgs) lib;};
in {
  imports = [inputs.devshell.flakeModule];

  perSystem = {
    pkgs,
    config,
    ...
  }: let
    apm = pkgs.apm-cli or (customLib.mkApmBin pkgs);
  in {
    devshells.default = {
      devshell = rec {
        name = "android-kvm";
        motd = "{202}Welcome to {91}${name} {202}devshell!{reset} \n $(menu)";
        startup = {
          git-hooks.text = ''
            ${config.pre-commit.installationScript}
          '';
          apm-init.text = customLib.mkApmInit pkgs apm;
        };
        packages =
          lib.attrsets.attrValues {
            # apm-cli isn't in nixpkgs-26.05-darwin (x86_64-darwin); mkApmBin runs
            # the same PyPI release via uv there.
            apm-cli = apm;
            inherit
              (pkgs)
              android-tools
              cargo
              clippy
              pkg-config
              rustc
              rust-analyzer
              rustfmt
              scrcpy
              ;
          }
          ++ lib.optionals pkgs.stdenv.isLinux [
            pkgs.libX11
            pkgs.libXtst
          ];
      };
    };
  };
}
