{ pkgs, lib, config, ... }: {
  name = "mcp-server-steam";

  packages = with pkgs; [
    cmake
    jq
    pkg-config
    sqlite
  ];

  languages.rust = {
    enable = true;
  };

  languages.javascript = {
    enable = true;
    package = pkgs.nodejs_22;
    npm.enable = true;
  };

  enterTest = ''
    cargo fmt --all --check
    RUSTFLAGS="-D warnings" cargo clippy --workspace --all-targets --all-features --locked
    cargo test --workspace --all-features --locked
  '';
}
