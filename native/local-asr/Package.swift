// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "JackVoiceASR",
    platforms: [.macOS(.v15)],
    dependencies: [
        .package(url: "https://github.com/xocialize/qwen3-asr-mlx-swift", revision: "60a4b5af20639902076a6be69a83b1930866d98c"),
        .package(url: "https://github.com/ml-explore/mlx-swift", from: "0.31.5"),
    ],
    targets: [
        .executableTarget(name: "JackVoiceASR", dependencies: [
            .product(name: "Qwen3ASR", package: "qwen3-asr-mlx-swift"),
            .product(name: "MLX", package: "mlx-swift"),
        ], swiftSettings: [.swiftLanguageMode(.v5)])
    ]
)
