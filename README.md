# Zeph

Rust Minecraft launcher with an auto-updating bootstrapper.

Download **Zeph.exe** from the Releases page. It fetches the latest launcher from GitHub, verifies it,
and starts it. Updates are automatic.

## Publishing (maintainers)
Push to `main`. GitHub Actions builds and publishes a new release automatically
(`Zeph.exe`, `launcher-windows-x64.zip`, `launcher-windows-x64.zip.sha256`).

## Local build
`cargo run -p launcher` (needs Java 21+ for current Minecraft versions).
