{
  lib,
  stdenv,
  rustPlatform,
  installShellFiles,
  git,
  python3,
}:
let
  cargoToml = lib.importTOML ./Cargo.toml;
in
rustPlatform.buildRustPackage (finalAttrs: {
  pname = "abacus";
  version = cargoToml.package.version;

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./LICENSE
      ./.cargo
      ./src
      ./tests
      ./docs/providers
    ];
  };

  cargoLock.lockFile = ./Cargo.lock;

  # Tests run separately through the flake's checks.
  doCheck = false;

  nativeBuildInputs = [ installShellFiles ];

  nativeCheckInputs = [
    git
    python3
  ];

  env.ABACUS_NO_ACTIVITY = "1";

  # Integration tests bind local 127.0.0.1 listeners.
  __darwinAllowLocalNetworking = true;

  # Nix allocates a PTY for builders; pipe stdout so console tests see a
  # non-terminal stdout as in CI and cannot race with theme env-var tests.
  checkPhase = ''
    set -o pipefail
    cargoCheckHook | cat
  '';

  postInstall = ''
    install -Dm644 LICENSE "$out/share/licenses/abacus/LICENSE"
  ''
  + lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
    installShellCompletion --cmd abacus \
      --bash <($out/bin/abacus completions bash) \
      --fish <($out/bin/abacus completions fish) \
      --zsh <($out/bin/abacus completions zsh)
  '';

  meta = {
    description = cargoToml.package.description;
    homepage = cargoToml.package.homepage;
    changelog = "${cargoToml.package.repository}/blob/v${finalAttrs.version}/CHANGELOG.md";
    license = {
      shortName = "abacus-mit-attribution";
      fullName = "Abacus License (Modified MIT License with Attribution Requirement)";
      url = "${cargoToml.package.repository}/blob/main/LICENSE";
      free = true;
      redistributable = true;
    };
    mainProgram = "abacus";
    platforms = lib.platforms.unix;
  };
})
