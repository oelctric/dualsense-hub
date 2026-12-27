# Build the installer and publish it as a GitHub release.
# First raise "version" in Cargo.toml and commit. The app offers any release
# whose number is higher than its own.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
if (git status --porcelain) { throw "Commit your changes first." }

# Compiled programs remember source folder paths, which include your Windows user
# name. Replace that part before anything is built for other people.
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$env:USERPROFILE=~"
cargo test --release
if ($LASTEXITCODE) { throw "Tests failed." }
cargo build --release
if ($LASTEXITCODE) { throw "Build failed." }

$target = (cargo metadata --format-version 1 --no-deps | ConvertFrom-Json).target_directory
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item "$target\release\DualSenseHub.exe" dist\DualSenseHub-Setup.exe -Force

git push origin HEAD
if ($LASTEXITCODE) { throw "Push failed." }
gh release create "v$version" dist\DualSenseHub-Setup.exe --target (git rev-parse HEAD) `
    --title "DualSense Hub $version" --generate-notes
if ($LASTEXITCODE) { throw "Release failed." }
