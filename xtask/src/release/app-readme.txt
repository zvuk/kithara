Kithara for macOS

Requires macOS 13 or later. This universal app runs on Apple Silicon and
Intel. Move Kithara.app to Applications or another writable folder.

The app includes its UI package, default skin, images, and licenses. Zvuk
catalogue and account connection are included. Connect your account in the
account settings. Your token stays in macOS Keychain. DRM parameters use the
intentional obfuscated embedding. User config lives at
~/Library/Application Support/Kithara/kithara.yaml.

The builder signs the app with its chosen certificate. This archive is not
notarized. An Apple Development signature confirms who signed the bytes, not
Developer ID trust.

Gatekeeper can block a downloaded copy. Check the sender and archive checksum
first. On macOS versions that offer it, open System Settings > Privacy &
Security > Open Anyway. Managed Macs can block that override.

Public distribution without manual approval needs a Developer ID Application
certificate and Apple notarization. This build does not claim either. Do not
disable Gatekeeper globally.

Editing files inside the app breaks its signature. Pass --config for external
config or --ui-package for another skin.
