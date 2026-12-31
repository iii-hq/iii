// swift-tools-version: 6.0
import PackageDescription

// The Rust core is built into IIIFFI.xcframework by scripts/build-xcframework.sh,
// which also generates Sources/III/Generated. Run it before building.
let package = Package(
    name: "iii-sdk",
    platforms: [.macOS(.v14), .iOS(.v17)],
    products: [
        .library(name: "III", targets: ["III"]),
    ],
    targets: [
        .binaryTarget(name: "iii_ffiFFI", path: "IIIFFI.xcframework"),
        .target(
            name: "III",
            dependencies: ["iii_ffiFFI"],
            linkerSettings: [.linkedFramework("SystemConfiguration"), .linkedFramework("Security")]
        ),
        .executableTarget(name: "iii-example", dependencies: ["III"], path: "Examples/iii-example"),
        .testTarget(name: "IIITests", dependencies: ["III"]),
    ]
)
