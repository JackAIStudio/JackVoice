import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { basename, join, resolve } from "node:path";

// SwiftPM compiles MLX's C++ and Swift, but not the Metal kernel library.
// Use the matching checked-out shaders, never a system Python installation.
export function buildLocalAsr({ identity, production }) {
  const cwd = resolve("native/local-asr");
  const dest = resolve("src-tauri/local-asr-bundle");
  const executable = join(dest, "JackVoiceASR");
  const build = join(cwd, ".build");
  const sources = join(build, "checkouts");
  const metal = join(sources, "mlx-swift/Source/Cmlx/mlx-generated/metal");
  const run = (cmd, args) => execFileSync(cmd, args, { cwd, stdio: "inherit" });
  mkdirSync(dest, { recursive: true });
  run("swift", ["build", "-c", "release", "--disable-automatic-resolution", "--product", "JackVoiceASR"]);
  copyFileSync(join(build, "release/JackVoiceASR"), executable);
  chmodSync(executable, 0o755);
  const swiftVersion = JSON.parse(readFileSync(join(cwd, "Package.resolved"), "utf8"))
    .pins.find(p => p.identity === "mlx-swift").state.revision;
  const library = join(build, "mlx-" + swiftVersion + ".metallib");
  if (!existsSync(library)) {
    const shaders = readdirSync(metal, { recursive: true }).filter(f => f.endsWith(".metal")).sort();
    if (!shaders.length) throw new Error("找不到 MLX 着色器");
    const air = shaders.map(file => {
      const out = join(build, basename(file, ".metal") + ".air");
      run("xcrun", ["-sdk", "macosx", "metal", "-c", "-mmacosx-version-min=15.0",
        "-fno-fast-math", "-Wno-c++17-extensions", "-Wno-c++20-extensions", "-I", metal,
        join(metal, file), "-o", out]);
      return out;
    });
    run("xcrun", ["-sdk", "macosx", "metallib", ...air, "-o", library]);
  }
  copyFileSync(library, join(dest, "mlx.metallib"));
  const notices = [];
  const packages = JSON.parse(readFileSync(join(cwd, "Package.resolved"), "utf8")).pins;
  for (const pkg of packages) {
    const name = basename(pkg.location, ".git");
    const dir = join(sources, name);
    const license = readdirSync(dir).filter(file => /^(LICENSE|NOTICE|ACKNOWLEDGMENTS)(\.(md|txt))?$/.test(file));
    if (!license.length) throw new Error("缺少许可文件 " + name);
    notices.push(pkg.location + " @ " + pkg.state.revision);
    for (const file of license) notices.push(readFileSync(join(dir, file), "utf8"));
  }
  writeFileSync(join(dest, "SWIFT-NOTICES.txt"), notices.join("\n\n"));
  run("/usr/bin/codesign", ["--force", "--options", "runtime", "--identifier", "com.jackvoice.local-asr",
    production ? "--timestamp" : "--timestamp=none", "--sign", identity || "-", executable]);
  run("/usr/bin/codesign", ["--verify", "--strict", executable]);
  return { bundle: { resources: { "local-asr-bundle/": "local-asr/" } } };
}
