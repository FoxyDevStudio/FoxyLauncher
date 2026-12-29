# Release signing policy

FoxyDevStudio publishes Windows x64 installers without an Authenticode publisher signature. Windows may display an unknown publisher warning. Starting with version 0.1.3, the launcher verifies a separate Tauri update signature before installation.

## Responsibilities

- [FoxyDevStudio](https://github.com/FoxyDevStudio) maintains the source code and reviews changes before tagging a release.
- The [Windows workflow](.github/workflows/windows-release.yml) checks the tag and version, builds the launcher and packages the NSIS installer. SHA-256 checks bind each handoff to the verified artifact.
- The maintainer signs the final installer for Tauri on a trusted Windows machine or an isolated updater runner. Before publication, both update manifests must pass the release package test, including verification against the embedded public key.
- Each release includes the installer, two signed update manifests and SHA256SUMS.txt. Report suspected tampering through [GitHub Issues](https://github.com/FoxyDevStudio/FoxyLauncher/issues) without sharing private data or credentials.

See the [privacy policy](PRIVACY.md) and [release instructions](SIGNING.md).
