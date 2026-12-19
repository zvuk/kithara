// swift-tools-version: 6.0

import Foundation
import PackageDescription

// Updated automatically by CI on release.
let version = "0.0.1-alpha4"
let checksum = "5a023bf4ddd28cfce36bcb60ced451e25e34d9b827a93973b5df014cb64a77e3"

// KITHARA_LOCAL_DEV - use locally built xcframework (for development).
// KITHARA_BINARY_BASE_URL - override binary download host (for GitLab mirror).
//
// GitHub (default): https://github.com/zvuk/kithara/releases/download
// GitLab:           https://gitlab.zvq.me/api/v4/projects/<id>/packages/generic/kithara
let environment = ProcessInfo.processInfo.environment
let localBinaryRelativePath = "apple/KitharaFFIInternal.xcframework"
let packageDirectory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
let localBinaryAbsolutePath = packageDirectory
    .appendingPathComponent(localBinaryRelativePath)
    .path
let localBinaryExists = FileManager.default.fileExists(atPath: localBinaryAbsolutePath)

func boolOverride(_ value: String?) -> Bool? {
    guard let value else {
        return nil
    }

    switch value.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
    case "1", "true", "yes":
        return true
    case "0", "false", "no":
        return false
    default:
        return nil
    }
}

let localDevOverride = boolOverride(environment["KITHARA_LOCAL_DEV"])
let useLocalBinary = localDevOverride ?? localBinaryExists

let binaryTarget: Target
if useLocalBinary {
    guard localBinaryExists else {
        fatalError(
            """
            KITHARA_LOCAL_DEV requires a local XCFramework, but the file was not found:
            \(localBinaryAbsolutePath)

            Build it with:
            cargo xtask apple build
            """
        )
    }

    binaryTarget = .binaryTarget(
        name: "KitharaFFIInternal",
        path: localBinaryRelativePath
    )
} else {
    let defaultBaseURL = "https://github.com/zvuk/kithara/releases/download"
    let baseURL = environment["KITHARA_BINARY_BASE_URL"] ?? defaultBaseURL
    binaryTarget = .binaryTarget(
        name: "KitharaFFIInternal",
        url: "\(baseURL)/v\(version)/KitharaFFIInternal.xcframework.zip",
        checksum: checksum
    )
}

let package = Package(
    name: "Kithara",
    platforms: [.iOS("15.6"), .macOS(.v13)],
    products: [
        .library(name: "Kithara", targets: ["Kithara"]),
        .library(name: "KitharaFFI", targets: ["KitharaFFI"]),
        .library(name: "KitharaRx", targets: ["KitharaRx"]),
    ],
    dependencies: [
        .package(url: "https://github.com/ReactiveX/RxSwift.git", from: "6.6.0"),
        .package(url: "https://github.com/swiftlang/swift-docc-plugin.git", from: "1.4.0"),
    ],
    targets: [
        // Low-level static library from Rust.
        binaryTarget,

        // UniFFI-generated Swift bindings.
        .target(
            name: "KitharaFFI",
            dependencies: [
                .target(name: "KitharaFFIInternal"),
            ],
            path: "apple/Sources/KitharaFFI",
            // The generated bindings keep the Swift 5 language mode: apps that
            // build this package compile this target in that mode, and
            // switching it breaks their builds. Everything written by hand
            // stays on Swift 6.
            swiftSettings: [.swiftLanguageMode(.v5)]
        ),

        // Swifty public API layer.
        .target(
            name: "Kithara",
            dependencies: ["KitharaFFI"],
            path: "apple/Sources/Kithara"
        ),

        // Optional RxSwift bridge over Kithara's Combine publishers.
        .target(
            name: "KitharaRx",
            dependencies: [
                "Kithara",
                .product(name: "RxSwift", package: "RxSwift"),
            ],
            path: "apple/Sources/KitharaRx"
        ),

        .testTarget(
            name: "KitharaTests",
            dependencies: ["Kithara"],
            path: "apple/Tests/KitharaTests"
        ),
    ]
)
