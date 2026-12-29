// swift-tools-version: 6.0

import Foundation
import PackageDescription

let version = "0.0.1-alpha5"
let checksum = "4ed0af87d1853f869a3d204eb09f7dd3a13b8a3149c9380e46bc74aaa8212b70"

let environment = ProcessInfo.processInfo.environment
var dependencies: [Package.Dependency] = [
    .package(url: "https://github.com/ReactiveX/RxSwift.git", from: "6.6.0"),
]
if environment["KITHARA_DOCS"] == "1" {
    dependencies.append(
        .package(url: "https://github.com/swiftlang/swift-docc-plugin.git", from: "1.4.0")
    )
}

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
    dependencies: dependencies,
    targets: [
        binaryTarget,

        .target(
            name: "KitharaFFI",
            dependencies: [
                .target(name: "KitharaFFIInternal"),
            ],
            path: "apple/Sources/KitharaFFI",
            // Generated bindings require Swift 5 mode for consumer compatibility.
            swiftSettings: [.swiftLanguageMode(.v5)]
        ),

        .target(
            name: "Kithara",
            dependencies: ["KitharaFFI"],
            path: "apple/Sources/Kithara"
        ),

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
